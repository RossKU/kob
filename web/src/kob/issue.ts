// Token issuance ("kob token create" in the browser): form model, validation and planning over
// the kob-wasm `issue` export.
//
// A creation is two transactions under KCC-23 (docs/spec/token-metadata.md).
// - `prep`, the preparation, spends the wallet's P2PK funding. Output 0 is the wallet's own P2PK of
//   exactly the genesis's carriers and fee, and the rest is change. Its payload declares the token
//   metadata: 0x00 + JSON with name, symbol, decimals and the optional description, image,
//   image_hash, website, x and telegram.
// - `built`, the genesis, spends that output 0. Input 0 authorises the KIP-20 genesis group, so
//   the covenant id commits to the declaration. It creates 1..N token outputs of the fixed-supply
//   KCC-20 reference and no change. The default program is the published public-mint build
//   `KCC20PublicMint` (3 / 3, no minter is created). The form can choose the standalone 3 / 3
//   build `KCC20Ref`.
//
// All protocol logic lives in Rust (`kob-protocol::issue`). This module only turns a human form
// into the wasm spec, selects funding and types the result. Both transactions are ordinary
// `BuiltTx`, so `kob.finalize` and `kob.validate` handle each unchanged. wallet/create.ts signs
// both under one confirmation and sends the preparation first.
import { schnorr } from '@noble/curves/secp256k1.js';
import { atFloor, describeFee, rebuildToCap, rememberFeeChoice, withUrgency, type FeeContext, type RatePick } from './fee-policy';
import type { PlanIssue } from './plan-types';
import { normalizeTicker } from './registry';
import { hasBadChar } from './display';
import { curveMinFill, curveNumbers, curveSpecOfSale, curveTable, parseSale, type CurveNumbers, type CurveTable, type SaleForm } from './curve';
import { AUTO_COIN, LOCK_TIME_THRESHOLD, MAX_LOCK_SPAN_MS, MAX_UNTIL, type LockKind } from './creator-lock';
import type { AnyState, BuiltTx, Hex, Kcc20State, KeyUtxo, TokenUtxo, U64 } from './types';
import { KobError, type KobWasm } from './wasm';
import { readDecimalText } from './number-text';

// ------------------------------------------------------------------------------- kob-wasm boundary

/**
 * Constants and rules exported by `kob.raw.issueLimits()`.
 * The UI reads them instead of hard-coding them.
 */
export interface IssueLimits {
  maxSupply: U64;
  maxGenesisOutputs: number;
  defaultCarrier: U64;
  defaultFeeRate: U64;
  minFeeRate: U64;
  /** Per-transaction mass limits of the node (rusty-kaspa v2.1.0 relay = the block limits). */
  txMassLimits: { compute: U64; transient: U64; storage: U64 };
  /** The share of each limit an issuance fills by default, in percent. */
  massMarginPercent: number;
  maxTokenInputs: number;
  maxTokenOutputs: number;
  maxDecimals: number;
  ticker: { minLength: number; maxLength: number; pattern: string };
  name: { minLength: number; maxLength: number };
  maxDisplayChars: number;
  /** The declaration's payload limit in bytes, codec byte included. Absent on older bindings. */
  maxMetadataBytes?: number;
  ownerSchemes: number[];
  covenantOwnerScheme: number;
  /** The standalone 3 / 3 reference program (request `program: '3x3'`). Issued only when chosen. */
  program: 'KCC20Ref';
  registryTemplateId: string;
  /**
   * The published public-mint build of the reference, the default issuance (request
   * `program: 'public-mint'`), with 3 / 3 slots.
   */
  publicMint: { program: 'KCC20PublicMint'; registryTemplateId: string; maxTokenInputs: number; maxTokenOutputs: number };
  extensionClass: string;
  extensionCommitment: Hex;
}

/** One holder of the initial supply, in the units of the wasm spec. */
export interface IssueHolderSpec {
  owner: Hex;
  ownerScheme: number;
  /** Base units. */
  amount: U64;
  borrowScheme?: number;
  borrowGuard?: Hex;
}

/** Request of the wasm `issue` export (kob-protocol JSON conventions). */
export interface IssueSpec {
  name: string;
  ticker: string;
  decimals: number;
  /** Base units. */
  supply: U64;
  holders: IssueHolderSpec[];
  extensionCommitment?: Hex;
  /** KAS (sompi) on every token output. */
  carrier?: U64;
  feeRate?: U64;
  funding: KeyUtxo[];
  /** The x-only key that receives the change (default: the owner of funding[0]). */
  changeTo?: Hex;
  allowBorrow?: boolean;
  description?: string;
  /** The picture's address, declared as `image` (registry `display.icon`). */
  icon?: string;
  /**
   * SHA-256 of the picture file's bytes, 64 hex characters. Declared lowercase as `image_hash`,
   * right after `image`. Needs `icon`.
   */
  imageHash?: string;
  website?: string;
  /** The token's X account: a handle or its address. Declared as `https://x.com/<handle>`. */
  x?: string;
  /** The token's Telegram: a handle or its address. Declared as `https://t.me/<handle>`. */
  telegram?: string;
  network?: string;
  /**
   * The share of each per-transaction mass limit the two transactions may fill, in percent.
   * Defaults to 90.
   */
  massMarginPercent?: number;
  /**
   * `public-mint` (default, `KCC20PublicMint`, the published build of the reference) or `3x3`
   * (`KCC20Ref`, the standalone 3 / 3).
   */
  program?: '3x3' | 'public-mint';
  /**
   * An unbound `KobCurveAsk` created in this genesis. Holder `custody` (owner zero, scheme 0x04) is
   * its custody.
   */
  curve?: IssueCurveSpec;
  /**
   * A creator lock (kob/creator-lock.ts). Holder `holder`, the funding key's (scheme 0), becomes
   * the lock's (owner scheme 0x03, its P2SH hash) and opens at `until` (unix ms) to the funding
   * key. The declaration carries it as `lock`. `kind` `auto` (kob-wasm's default is `manual`)
   * makes it open by itself: the holder is owned by the `KobLockAuto` script, the genesis pays the
   * 1 KAS lock coin to its address, and the declaration adds `"lock_kind":"auto"`.
   */
  lock?: { holder: number; until: U64; kind?: LockKind };
}

/** The curve of an `IssueSpec` (kob-wasm fills the maker, the token fields, `total` and `amountLeft`). */
export interface IssueCurveSpec {
  custody: number;
  levelSize: U64;
  table: U64[];
  minFill: U64;
  tip?: U64;
  activeFrom?: U64;
  /** KAS on the curve's UTXO, by default the token carrier. */
  carrier?: U64;
}

/** Where the genesis placed its curve. */
export interface IssueCurve {
  covenantId: Hex;
  output: number;
  /** The token output that is its custody. */
  custody: number;
  carrier: U64;
  /** The unbound `KobCurveAsk`. */
  state: Extract<AnyState, { kind: 'KobCurveAsk' }>;
}

/** One token output of the issued genesis. */
export interface IssueTokenOutput {
  index: number;
  amount: U64;
  owner: Hex;
  ownerScheme: number;
  borrowScheme: number;
  borrowGuard: Hex;
}

/** The issued token's facts as the genesis creates them. */
export interface IssueToken {
  covenantId: Hex;
  program: 'KCC20Ref' | 'KCC20PublicMint';
  templateHash: Hex;
  extensionCommitment: Hex;
  name: string;
  ticker: string;
  decimals: number;
  /** Base units. */
  supply: U64;
  /** KAS (sompi) on every token output. */
  carrier: U64;
  outputs: IssueTokenOutput[];
}

/**
 * The issued token's facts in the format of a `registry/tokens.json` entry
 * (`registry/tokens.schema.json`, `$defs.token`).
 * It holds the covenant id, program, extension commitment, decimals and what the token declared,
 * for tools and community token lists that read that format. It is not a listing request. KOB
 * keeps no list of approved tokens, and the token trades without any entry.
 */
export interface RegistryTokenEntry {
  ticker: string;
  name: string;
  family: 'kcc20';
  covenant_id: Hex;
  template_id: string;
  extension_commitment: Hex | null;
  extension_class: string;
  decimals: number;
  /** Legacy fields. They are not emitted for a new token, and the registry ignores them. */
  lot_size?: number | null;
  tick?: number | null;
  max_token_inputs?: number;
  max_token_outputs?: number;
  /** Not yet checked against a chain UTXO by whoever adopts the entry. */
  verified: false;
  display?: { description?: string; website?: string; icon?: string; x?: string; telegram?: string; kcc23?: Record<string, unknown> };
}

/** The documents an issuance produces. */
export interface IssueDocs {
  /**
   * `supply.json` (kob-token-supply/1): what was issued and where.
   * Its `kcc23` names the preparation.
   */
  supply: Record<string, unknown>;
  /** The token metadata the preparation declares on chain (KCC-23; KOB's field names). */
  metadata: Record<string, unknown>;
  registryEntry: RegistryTokenEntry;
  /**
   * The KCC-23 launch proof (`kob-kcc23-proof/1`): both transactions in the fields their ids
   * commit to. Anyone can verify it.
   */
  launchProof: Record<string, unknown>;
}

/** What the preparation declares. */
export interface IssueDeclaration {
  /** The JSON text, exactly as committed. */
  json: string;
  /** The payload, hex: `00` + the UTF-8 JSON. */
  payload: Hex;
  /**
   * Sompi of the preparation's output 0, which is the wallet's own until the genesis spends it.
   * It is the genesis's carriers and fee.
   */
  funding: U64;
}

/** The creator lock a creation declares (kob-wasm `issue` `lock`), and the holder it owns. */
export interface IssueLock {
  /** Unix ms. */
  until: U64;
  key: Hex;
  /** The owner's redeem script: the terms (manual) or the `KobLockAuto` script (auto). */
  script: Hex;
  authority: Hex;
  holder: number;
  /** Manual or automatic. An older binding says nothing: manual. */
  kind?: LockKind;
  /** An automatic lock's coin: the genesis output paying the lock's address. */
  coinOutput?: number | null;
}

/** The two planned transactions of an issuance, with the token and its documents. */
export interface IssueResult {
  /** Step 1: the preparation, declaring the metadata (KCC-23). */
  prep: BuiltTx;
  /** Step 2: the genesis, spending `prep`'s output 0. */
  built: BuiltTx;
  declaration: IssueDeclaration;
  token: IssueToken;
  docs: IssueDocs;
  /** The curve this genesis places ("Sell on a curve"). */
  curve?: IssueCurve;
  /** The creator lock this creation declares ("Lock my share until"). */
  lock?: IssueLock;
  warnings: string[];
}

interface RawIssue {
  issue(spec: string): string;
  issueLimits(): string;
}

/** Typed access to the issuance exports through `kob.raw`. Older bindings do not have them. */
function rawIssue(kob: KobWasm): RawIssue {
  const r = kob.raw as unknown as Partial<RawIssue>;
  if (typeof r.issue !== 'function' || typeof r.issueLimits !== 'function') {
    throw new KobError('the loaded kob-wasm bindings do not export issue: rebuild them (npm run build:wasm)', 'issue');
  }
  return r as RawIssue;
}

const limitsCache = new WeakMap<object, IssueLimits>();

/** Limits and rules of the issuance flow (maximum supply, ticker rules, default carrier, ...). */
export function issueLimits(kob: KobWasm): IssueLimits {
  let l = limitsCache.get(kob.raw);
  if (!l) {
    const raw = rawIssue(kob);
    try {
      l = JSON.parse(raw.issueLimits()) as IssueLimits;
    } catch (e) {
      throw new KobError(e instanceof Error ? e.message : String(e), 'issueLimits');
    }
    limitsCache.set(kob.raw, l);
  }
  return l;
}

/**
 * Plans an issuance from an already-resolved spec: `kob.raw.issue` with typed input and output.
 * Throws KobError with the protocol's reason.
 */
export function issueRaw(kob: KobWasm, spec: IssueSpec): IssueResult {
  const raw = rawIssue(kob);
  try {
    return JSON.parse(raw.issue(JSON.stringify(spec))) as IssueResult;
  } catch (e) {
    if (e instanceof KobError) throw e;
    throw new KobError(e instanceof Error ? e.message : String(e), 'issue');
  }
}

// ----------------------------------------------------------------------------- amounts and tickers

/**
 * Decimal text to an integer scaled by 10^fractionDigits.
 * The `precision` error means more fractional digits than allowed.
 */
export function parseDecimal(text: string, fractionDigits: number): { value: bigint } | { error: 'syntax' | 'precision' } {
  // The shared rule of typed numbers (kob/number-text.ts): a comma is refused, never dropped.
  const r = readDecimalText(text);
  if (!r.ok) return { error: 'syntax' };
  const { frac } = r;
  if (frac.length > fractionDigits) {
    // Trailing zeros beyond the precision carry no information ("1.500" with 2 decimals is 1.5).
    if (/[^0]/.test(frac.slice(fractionDigits))) return { error: 'precision' };
  }
  const scaled = frac.slice(0, fractionDigits).padEnd(fractionDigits, '0');
  return { value: BigInt(r.whole + scaled) };
}

/** Base units to a decimal string ("1500" with 2 decimals -> "15"; "1505" -> "15.05"). */
export function formatUnits(value: bigint, decimals: number): string {
  const s = value.toString().padStart(decimals + 1, '0');
  const whole = s.slice(0, s.length - decimals);
  const frac = decimals === 0 ? '' : s.slice(s.length - decimals).replace(/0+$/, '');
  return frac ? `${whole}.${frac}` : whole;
}

/**
 * Homoglyph normalisation of tickers (registry.ts), for the look-alike warning below.
 * A shared ticker never blocks an issuance.
 */
export { normalizeTicker };

const HEX32 = /^[0-9a-f]{64}$/;

function isXOnlyKey(hex: Hex): boolean {
  try {
    schnorr.utils.lift_x(BigInt(`0x${hex}`));
    return true;
  } catch {
    return false;
  }
}

// -------------------------------------------------------------------------------------------- form

/** One holder of the issuance form: an owner and an amount in whole tokens. */
export interface IssueHolderForm {
  /** 64 hex chars: an x-only key (scheme 0), a key or script hash (1..3) or a covenant id (4). */
  owner: Hex;
  ownerScheme: number;
  /** Whole tokens, decimal text (up to `decimals` fractional digits). */
  amount: string;
  borrowScheme?: number;
  borrowGuard?: Hex;
}

/**
 * The program a form issues: the published public-mint build of the reference (the default,
 * 3 / 3) or the standalone 3 / 3 build (`KCC20Ref`). The standalone build has cheaper transfers,
 * but other indexers do not recognise it.
 */
export type IssueProgramChoice = 'public-mint' | '3x3';

/** The issuance form as the user fills it: text for the fields, decimal text for amounts. */
export interface IssueForm {
  /** Absent = `public-mint` */
  program?: IssueProgramChoice;
  name: string;
  /** Exactly as it will be issued: 2..12 characters A-Z 0-9. */
  ticker: string;
  decimals: number;
  /** Whole tokens, decimal text (up to `decimals` fractional digits). The supply is fixed. */
  supply: string;
  /** Empty = the whole supply to the maker. */
  holders: IssueHolderForm[];
  /** KAS carried by every token output, decimal text. Empty means the default carrier. */
  carrier: string;
  description: string;
  icon: string;
  /** SHA-256 of the picture file (64 hex). Empty means none. Needs `icon`. */
  imageHash?: string;
  website: string;
  /**
   * The token's X (Twitter) account: a handle (`@name`) or its https:// address. Optional. It
   * reaches the registry entry and the metadata only.
   */
  x?: string;
  /**
   * The token's Telegram: a handle or its https://t.me/ address. Optional. It reaches the
   * registry entry and the metadata only.
   */
  telegram?: string;
  /** Permit a non-zero borrow scheme on non-covenant holders (never set by the default form). */
  allowBorrow?: boolean;
  /**
   * "After creation" offers keep all, sell at one price (a KobAsk placed once the token exists) or
   * sell on a curve (a KobCurveAsk in the genesis). The sale takes the wallet's share, and what is
   * kept is a separate output of the wallet.
   */
  sale?: SaleForm;
  /**
   * "Lock my share until", a unix time in milliseconds as decimal text, empty or absent for none.
   * It locks what the wallet keeps on chain until then (kob/creator-lock.ts). With a sale that is
   * the kept share, and without one it is the wallet's share.
   */
  lockUntil?: string;
  /**
   * How the lock opens: `auto` (the default), by itself after the date, released by anyone to
   * the wallet; `manual`, the wallet signs the unlock (Settings, "Manual unlock").
   */
  lockKind?: LockKind;
}

/** A blank form with the default decimals. */
export function emptyIssueForm(): IssueForm {
  return { name: '', ticker: '', decimals: 8, supply: '', holders: [], carrier: '', description: '', icon: '', website: '' };
}

/**
 * A form after parsing, in base units and sompi.
 * `holders` is empty when the form uses the default (all to the maker).
 */
interface ParsedForm {
  supply: bigint;
  holders: { owner: Hex; ownerScheme: number; amount: bigint; borrowScheme: number; borrowGuard: Hex }[];
  carrier: bigint;
}

const ZERO32 = '0'.repeat(64);

function issue(code: string, message: string, field?: string, params?: PlanIssue['params'], severity: PlanIssue['severity'] = 'error'): PlanIssue {
  return { code, severity, message, ...(field ? { field } : {}), ...(params ? { params } : {}) };
}

/**
 * Validation with the parsed values (null when the numbers do not parse).
 * The rules are those of `kob-protocol::issue` and `registry.rs`.
 */
function analyze(form: IssueForm, limits: IssueLimits, registryTickers: Iterable<string> = []): { issues: PlanIssue[]; parsed: ParsedForm | null } {
  const issues: PlanIssue[] = [];
  let ok = true;
  const err = (code: string, message: string, field?: string, params?: PlanIssue['params']) => {
    ok = false;
    issues.push(issue(code, message, field, params));
  };

  // name
  const name = form.name.trim();
  if (name === '') err('name.empty', 'Enter a token name.', 'name');
  else if ([...name].length > limits.name.maxLength) err('name.too_long', `The name is at most ${limits.name.maxLength} characters.`, 'name', { max: limits.name.maxLength });
  else if (hasBadChar(name)) err('name.bad_chars', 'The name must not contain control, invisible or direction-changing characters.', 'name');

  // ticker
  const t = form.ticker;
  if (t.length < limits.ticker.minLength || t.length > limits.ticker.maxLength) {
    err('ticker.length', `The ticker is ${limits.ticker.minLength} to ${limits.ticker.maxLength} characters.`, 'ticker', { min: limits.ticker.minLength, max: limits.ticker.maxLength });
  } else if (!new RegExp(limits.ticker.pattern).test(t)) {
    err('ticker.chars', 'The ticker uses only capital letters A-Z and digits 0-9.', 'ticker');
  } else {
    // A warning, never a refusal. Tickers are not unique and the covenant id is the identity.
    // Refusing a ticker because another token carries it (or one like it) would be KOB choosing
    // between tokens (curation). The issuer sees the warning before choosing.
    const norm = normalizeTicker(t);
    const warn = (code: string, message: string, params: PlanIssue['params']) => issues.push(issue(code, message, 'ticker', params, 'warning'));
    for (const existing of registryTickers) {
      if (existing === t) {
        warn('ticker.exists', `Another token in the registry already uses the ticker ${t}. Both can be issued and traded; the covenant id tells them apart.`, { ticker: t });
        break;
      }
      if (normalizeTicker(existing) === norm) {
        warn('ticker.lookalike', `The ticker ${t} looks like the ticker ${existing} of another token in the registry (O and 0, I, L and 1, S and 5, B and 8, rn and m look alike). Both can be issued and traded; the covenant id tells them apart.`, { ticker: t, existing });
        break;
      }
    }
  }

  // decimals
  const decimalsOk = Number.isInteger(form.decimals) && form.decimals >= 0 && form.decimals <= limits.maxDecimals;
  if (!decimalsOk) err('decimals.invalid', `Decimals is a whole number from 0 to ${limits.maxDecimals}.`, 'decimals', { max: limits.maxDecimals });
  const decimals = decimalsOk ? form.decimals : 0;

  // supply
  const maxSupply = BigInt(limits.maxSupply);
  let supply: bigint | null = null;
  const ps = parseDecimal(form.supply, decimals);
  if ('error' in ps) {
    if (!decimalsOk && ps.error === 'precision') {
      // The decimals error already explains it.
    } else if (ps.error === 'precision') err('supply.precision', `The supply has more than ${decimals} decimal places.`, 'supply', { decimals });
    else err('supply.invalid', 'Enter the supply as a number, for example 1000000.', 'supply');
  } else if (ps.value === 0n) {
    err('supply.zero', 'The supply must be greater than zero.', 'supply');
  } else if (ps.value > maxSupply) {
    err('supply.too_large', `The supply is at most ${formatUnits(maxSupply, decimals)} tokens at ${decimals} decimals.`, 'supply', { max: maxSupply });
  } else {
    supply = ps.value;
  }

  // holders
  const holders: ParsedForm['holders'] = [];
  if (form.holders.length > limits.maxGenesisOutputs) {
    err('holders.too_many', `At most ${limits.maxGenesisOutputs} holders can receive tokens in the issuance.`, 'holders', { max: limits.maxGenesisOutputs });
  } else if (form.holders.length > slotsOf(form, limits).maxTokenOutputs) {
    const slots = slotsOf(form, limits);
    issues.push(
      issue(
        'holders.consolidation',
        `More than ${slots.maxTokenOutputs} holders: moving these token outputs together later takes several transfers of at most ${slots.maxTokenInputs} inputs each.`,
        'holders',
        { holders: form.holders.length, maxInputs: slots.maxTokenInputs },
        'warning',
      ),
    );
  }
  let sum = 0n;
  let sumOk = form.holders.length > 0;
  form.holders.forEach((h, i) => {
    const f = (k: string) => `holders[${i}].${k}`;
    const owner = h.owner.trim().toLowerCase();
    let holderOk = true;
    const herr = (code: string, message: string, field: string, params?: PlanIssue['params']) => {
      holderOk = false;
      err(code, message, field, params);
    };
    if (!Number.isInteger(h.ownerScheme) || !limits.ownerSchemes.includes(h.ownerScheme)) {
      herr('holder.scheme.invalid', `Holder ${i + 1}: unknown owner scheme.`, f('ownerScheme'));
    }
    if (!HEX32.test(owner)) {
      herr('holder.owner.invalid', `Holder ${i + 1}: the owner is 64 hexadecimal characters.`, f('owner'));
    } else if (h.ownerScheme === 0 && !isXOnlyKey(owner)) {
      // An unspendable key would burn the tokens.
      herr('holder.owner.not_a_key', `Holder ${i + 1}: the owner is not a valid public key, the tokens could never be spent.`, f('owner'));
    }
    const pa = parseDecimal(h.amount, decimals);
    let amount = 0n;
    if ('error' in pa) {
      if (pa.error === 'precision') herr('holder.amount.precision', `Holder ${i + 1}: more than ${decimals} decimal places.`, f('amount'), { decimals });
      else herr('holder.amount.invalid', `Holder ${i + 1}: enter the amount as a number.`, f('amount'));
    } else if (pa.value === 0n) {
      herr('holder.amount.zero', `Holder ${i + 1}: the amount must be greater than zero.`, f('amount'));
    } else {
      amount = pa.value;
    }
    const borrowScheme = h.borrowScheme ?? 0;
    const borrowGuard = (h.borrowGuard ?? ZERO32).toLowerCase();
    if (!Number.isInteger(borrowScheme) || borrowScheme < 0 || borrowScheme > 3) {
      herr('holder.borrow.scheme', `Holder ${i + 1}: unknown borrow scheme.`, f('borrowScheme'));
    } else if (h.ownerScheme === limits.covenantOwnerScheme && (borrowScheme !== 0 || borrowGuard !== ZERO32)) {
      // Borrows churn the outpoint and break outpoint-bound claims.
      herr('holder.borrow.covenant', `Holder ${i + 1}: tokens held by a covenant cannot enable borrowing.`, f('borrowScheme'));
    } else if (borrowScheme !== 0 && !form.allowBorrow) {
      herr('holder.borrow.flag', `Holder ${i + 1}: borrowing needs the explicit allow-borrow option.`, f('borrowScheme'));
    } else if (borrowScheme === 0 && borrowGuard !== ZERO32) {
      herr('holder.borrow.guard', `Holder ${i + 1}: the borrow guard must be empty while borrowing is disabled.`, f('borrowGuard'));
    } else if (!HEX32.test(borrowGuard)) {
      herr('holder.borrow.guard', `Holder ${i + 1}: the borrow guard is 64 hexadecimal characters.`, f('borrowGuard'));
    }
    if (holderOk) {
      sum += amount;
      holders.push({ owner, ownerScheme: h.ownerScheme, amount, borrowScheme, borrowGuard });
    } else {
      sumOk = false;
    }
  });
  if (supply !== null && sumOk && form.holders.length > 0 && sum !== supply) {
    err('holders.sum_mismatch', `The holders receive ${formatUnits(sum, decimals)} tokens but the supply is ${formatUnits(supply, decimals)}.`, 'holders', {
      holders: sum,
      supply,
    });
  }

  // carrier
  let carrier = BigInt(limits.defaultCarrier);
  if (form.carrier.trim() !== '') {
    const pc = parseDecimal(form.carrier, 8);
    if ('error' in pc) {
      err(pc.error === 'precision' ? 'carrier.precision' : 'carrier.invalid', 'Enter the KAS per token output as a number with at most 8 decimal places.', 'carrier');
    } else if (pc.value === 0n) {
      err('carrier.zero', 'The KAS per token output must be greater than zero.', 'carrier');
    } else {
      carrier = pc.value;
    }
  }

  // The declaration on chain (KCC-23): name, symbol and decimals, then the optional fields, at most
  // `maxMetadataBytes`. The Rust rule is measured the way it serialises, with the same fields in
  // the same order.
  const maxBytes = limits.maxMetadataBytes;
  if (maxBytes) {
    const bytes = metadataBytes(form);
    if (bytes > maxBytes) err('metadata.too_large', `The token details take ${bytes} bytes on chain, at most ${maxBytes}: shorten the description or the links.`, 'description', { bytes, max: maxBytes });
  }

  // Display text follows the registry's rules, so the proposed entry is accepted.
  const disp = (v: string, field: 'description' | 'website' | 'icon') => {
    const s = v.trim();
    if (s === '') return;
    if ([...s].length > limits.maxDisplayChars || hasBadChar(s)) {
      err(`${field}.invalid`, `The ${field} is at most ${limits.maxDisplayChars} characters without control characters.`, field, { max: limits.maxDisplayChars });
    } else if (field === 'website' && !s.startsWith('https://')) {
      err('website.https', 'The website must be an https:// address.', field);
    } else if (field === 'icon' && !(s.startsWith('https://') || s.startsWith('ipfs://'))) {
      err('icon.scheme', 'The icon must be an https:// or ipfs:// address.', field);
    }
  };
  disp(form.description, 'description');
  disp(form.website, 'website');
  disp(form.icon, 'icon');
  // The picture's hash (KCC-0021's `image_hash`): the SHA-256 of the file, 64 hex characters, only
  // next to an address.
  const imageHash = (form.imageHash ?? '').trim();
  if (imageHash !== '') {
    if (!/^[0-9a-fA-F]{64}$/.test(imageHash)) err('imagehash.invalid', 'The picture hash must be 64 hexadecimal characters (the SHA-256 of the image file).', 'imageHash');
    else if (form.icon.trim() === '') err('imagehash.needs_icon', 'A picture hash needs the picture address.', 'imageHash');
  }
  // The token's social accounts: a handle or the account's https:// address. The registry keeps
  // the address.
  for (const kind of ['x', 'telegram'] as const) {
    const v = (form[kind] ?? '').trim();
    if (v !== '' && socialUrl(kind, v) === null) {
      err(kind === 'x' ? 'x.invalid' : 'telegram.invalid', kind === 'x' ? 'Enter the X account as @name or https://x.com/name.' : 'Enter the Telegram as @name or https://t.me/name.', kind);
    }
  }

  // "Lock my share until" takes a unix-ms time in the future, at most 10 years away. The consensus
  // reads a lock time below 5 x 10^11 as a DAA score.
  const lockUntil = (form.lockUntil ?? '').trim();
  if (lockUntil !== '') {
    if (!/^\d{1,16}$/.test(lockUntil) || BigInt(lockUntil) < LOCK_TIME_THRESHOLD || BigInt(lockUntil) > MAX_UNTIL) err('lock.invalid', 'Choose the date your share opens.', 'lock');
    else if (BigInt(lockUntil) <= BigInt(Date.now())) err('lock.past', 'The date your share opens must be in the future.', 'lock');
    else if (BigInt(lockUntil) > BigInt(Date.now()) + MAX_LOCK_SPAN_MS) err('lock.far', 'The date your share opens must be within 10 years.', 'lock');
  }

  return { issues, parsed: ok && supply !== null ? { supply, holders, carrier } : null };
}

/**
 * Bytes of the declaration a form makes (codec byte included).
 * KOB's fields in KOB's order, as kob-protocol `TokenMetadata::json` writes them.
 */
export function metadataBytes(form: Pick<IssueForm, 'name' | 'ticker' | 'decimals' | 'description' | 'icon' | 'imageHash' | 'website' | 'x' | 'telegram' | 'lockUntil' | 'lockKind'>): number {
  const opt = (k: string, v: string | null | undefined) => (v && v.trim() ? `,"${k}":${JSON.stringify(v.trim())}` : '');
  const x = form.x ? socialUrl('x', form.x) : null;
  const telegram = form.telegram ? socialUrl('telegram', form.telegram) : null;
  const json =
    `{"name":${JSON.stringify(form.name.trim())},"symbol":${JSON.stringify(form.ticker)},"decimals":${Number.isInteger(form.decimals) ? form.decimals : 0}` +
    `${opt('description', form.description)}${opt('image', form.icon)}${opt('image_hash', form.imageHash?.toLowerCase())}${opt('website', form.website)}${opt('x', x)}${opt('telegram', telegram)}${opt('lock', form.lockUntil?.trim() ? LOCK_SCRIPT_PLACEHOLDER : '')}${opt('lock_kind', form.lockUntil?.trim() && form.lockKind !== 'manual' ? 'auto' : '')}}`;
  return 1 + new TextEncoder().encode(json).length;
}

/**
 * A creator lock's script in the declaration. It is 88 hex characters whatever its terms, and only
 * its length is measured.
 */
const LOCK_SCRIPT_PLACEHOLDER = '0'.repeat(88);

/** Token inputs / outputs per transfer of the program the form issues. */
export function slotsOf(form: Pick<IssueForm, 'program'>, limits: IssueLimits): { maxTokenInputs: number; maxTokenOutputs: number } {
  return form.program === '3x3' ? limits : limits.publicMint;
}

/**
 * Validates an issuance form. `error` issues block the plan and `warning` issues are shown.
 * `registryTickers` are the tickers already in the registry.
 */
export function validateIssueForm(form: IssueForm, limits: IssueLimits, registryTickers?: Iterable<string>): PlanIssue[] {
  return analyze(form, limits, registryTickers).issues;
}

// ---------------------------------------------------------------------------------------- planning

/** Thrown by `planIssue` for an invalid form or insufficient funds. */
export class IssueFormError extends Error {
  readonly issues: PlanIssue[];
  constructor(issues: PlanIssue[]) {
    super(issues.map((i) => i.message).join(' '));
    this.name = 'IssueFormError';
    this.issues = issues;
  }
}

/** Options of `planIssue`. */
export interface PlanIssueOptions {
  /** The wallet's spendable P2PK KAS UTXOs. The caller has applied coinbase maturity. */
  funding: KeyUtxo[];
  /** The wallet's x-only key: the default sole holder and the signer of every funding input. */
  maker: Hex;
  network: string;
  /**
   * Sompi per mass unit (default: the relay minimum from the limits). With an explicit rate the
   * fee policy (`fees`) is not asked.
   */
  feeRate?: bigint;
  /**
   * Dynamic fee policy and the node's estimate (kob/fee-policy.ts). The issuance pays the normal
   * bucket. Absent means the relay minimum.
   */
  fees?: FeeContext;
  /** Set by the planner: the pick behind `feeRate` */
  feePick?: RatePick;
  /** Where change returns (default: maker). */
  changeTo?: Hex;
  /** Tickers already in the registry, for the shared and look-alike ticker warning. */
  registryTickers?: Iterable<string>;
  /** Default: `issueLimits(kob)`. */
  limits?: IssueLimits;
}

/** A planned issuance: the two transactions plus the spec sent to kob-wasm and the fee. */
export interface IssuePlan extends IssueResult {
  /** The spec sent to kob-wasm (with the funding actually used). */
  spec: IssueSpec;
  /** Network fee in sompi: the preparation's and the genesis's together. */
  fee: bigint;
  /** The sale chosen under "After creation". */
  sale?: PlannedSale;
}

/**
 * A sale of the creation, with the base units for sale and kept, and the genesis output that holds
 * the part for sale.
 */
export interface PlannedSale {
  mode: 'ask' | 'curve';
  sell: bigint;
  keep: bigint;
  /** For a curve, its custody. For one price, the wallet output the ask spends. */
  output: number;
  /** Sompi if sold out. */
  total: bigint;
  curve?: { table: CurveTable; minFill: bigint; numbers: CurveNumbers };
  /** For one price, sompi per whole token. */
  price?: bigint;
}

/**
 * Rough mass of a creation: the preparation with its payload and the genesis with `outputs` token
 * outputs. It only sizes the funding selection. The exact fees come from kob-wasm.
 */
const estimateFeeMass = (outputs: number): bigint => 5_000n + 1_500n * BigInt(outputs);

/**
 * Validates the form, selects funding and plans the genesis.
 * Funding takes the largest UTXOs first, so it uses the fewest inputs. It covers all carriers plus
 * a fee reserve and grows while kob-wasm reports a shortfall.
 * Throws `IssueFormError` for invalid forms and insufficient funds, and `KobError` for protocol
 * rejections. Nothing is signed or sent here.
 */
export function planIssue(kob: KobWasm, form: IssueForm, opts0: PlanIssueOptions): IssuePlan {
  const opts = withUrgency(opts0, 'normal');
  try {
    return planIssueAt(kob, form, opts);
  } catch (e) {
    // The wallet cannot pay the fee at the picked rate, so try the floor before giving up.
    // The estimate must not make a payable issuance impossible.
    const low = e instanceof IssueFormError && e.issues.some((i) => i.code === 'funds.insufficient') ? atFloor(opts) : null;
    if (!low) throw e;
    try {
      return planIssueAt(kob, form, low);
    } catch {
      throw e;
    }
  }
}

function planIssueAt(kob: KobWasm, form: IssueForm, opts: PlanIssueOptions): IssuePlan {
  const limits = opts.limits ?? issueLimits(kob);
  const { issues, parsed } = analyze(form, limits, opts.registryTickers);
  if (!parsed) throw new IssueFormError(issues);
  const maker = opts.maker.toLowerCase();
  if (!HEX32.test(maker)) throw new IssueFormError([issue('maker.invalid', 'The wallet key is not a 32-byte x-only public key.', undefined)]);

  const feeRate = opts.feeRate ?? BigInt(limits.defaultFeeRate);
  let holders: IssueHolderSpec[] =
    parsed.holders.length > 0
      ? parsed.holders.map((h) => ({
          owner: h.owner,
          ownerScheme: h.ownerScheme,
          amount: h.amount.toString(),
          ...(h.borrowScheme !== 0 ? { borrowScheme: h.borrowScheme, borrowGuard: h.borrowGuard } : {}),
        }))
      : [{ owner: maker, ownerScheme: 0, amount: parsed.supply.toString() }];
  // For "After creation", the sale takes the wallet's share, and the kept part is a separate output
  // of the wallet.
  let curve: IssueCurveSpec | undefined;
  let sale: PlannedSale | undefined;
  if (form.sale && form.sale.mode !== 'keep') {
    const at = holders.findIndex((h) => h.owner === maker && h.ownerScheme === 0);
    if (at < 0) throw new IssueFormError([issue('sale.no_share', 'Your wallet receives no tokens to sell: give it a share of the supply.')]);
    const ps = parseSale(form.sale, BigInt(holders[at]!.amount), form.decimals);
    if (!ps.parsed) throw new IssueFormError(ps.issues);
    const p = ps.parsed;
    const scale = 10n ** BigInt(form.decimals);
    const kept: IssueHolderSpec[] = p.keep > 0n ? [{ owner: maker, ownerScheme: 0, amount: p.keep.toString() }] : [];
    const forSale: IssueHolderSpec =
      p.mode === 'curve' ? { owner: ZERO32, ownerScheme: limits.covenantOwnerScheme, amount: p.sell.toString() } : { owner: maker, ownerScheme: 0, amount: p.sell.toString() };
    holders = [...holders.slice(0, at), forSale, ...kept, ...holders.slice(at + 1)];
    if (p.mode === 'curve') {
      let table: CurveTable;
      try {
        table = curveTable(kob, curveSpecOfSale(p, scale));
      } catch (e) {
        throw new IssueFormError([issue('sale.curve.invalid', e instanceof Error ? e.message : String(e))]);
      }
      const minFill = curveMinFill(kob, p.sell, table.table[0]!, table.levelSize, scale);
      curve = { custody: at, levelSize: table.levelSize.toString(), table: table.table.map(String), minFill: minFill.toString() };
      sale = { mode: 'curve', sell: p.sell, keep: p.keep, output: at, total: table.realised, curve: { table, minFill, numbers: curveNumbers(table, p.sell, scale) } };
    } else {
      sale = { mode: 'ask', sell: p.sell, keep: p.keep, output: at, total: p.total, price: p.price };
    }
  }
  // "Lock my share until" locks the share the wallet keeps. With a sale that is the kept part,
  // inserted right after the part for sale. Otherwise it is the wallet's share.
  let lock: IssueSpec['lock'];
  const lockUntil = (form.lockUntil ?? '').trim();
  if (lockUntil !== '') {
    let holder: number;
    if (sale) {
      if (sale.keep <= 0n) throw new IssueFormError([issue('lock.no_keep', 'Keep a share in your wallet to lock it: everything goes on sale.', 'lock')]);
      holder = sale.output + 1;
    } else {
      holder = holders.findIndex((h) => h.owner === maker && h.ownerScheme === 0);
      if (holder < 0) throw new IssueFormError([issue('lock.no_share', 'Your wallet receives no tokens to lock: give it a share of the supply.', 'lock')]);
    }
    lock = { holder, until: lockUntil, kind: form.lockKind === 'manual' ? 'manual' : 'auto' };
  }
  // A curve's own UTXO carries KAS too, the token carrier. An automatic lock's coin is one more
  // output, of AUTO_COIN.
  const autoCoin = lock?.kind === 'auto' ? AUTO_COIN : 0n;
  const outputs = BigInt(holders.length + (curve ? 1 : 0));

  // Only plain P2PK UTXOs of the maker can fund the genesis, because the wallet signs every input
  // with its one key.
  const candidates = opts.funding
    .filter((u) => u.pubkey.toLowerCase() === maker && !u.covenantId)
    .sort((a, b) => (BigInt(a.amount) === BigInt(b.amount) ? 0 : BigInt(a.amount) > BigInt(b.amount) ? -1 : 1));
  const carriers = parsed.carrier * outputs + autoCoin;
  const have = candidates.reduce((s, u) => s + BigInt(u.amount), 0n);
  const shortfall = () =>
    new IssueFormError([
      issue(
        'funds.insufficient',
        `Not enough KAS: the issuance locks ${formatUnits(carriers, 8)} KAS in ${outputs + (autoCoin > 0n ? 1n : 0n)} output(s) (returned when the tokens are spent or consolidated) plus the network fee; the wallet has ${formatUnits(have, 8)} KAS spendable.`,
        undefined,
        { need: carriers, have },
      ),
    ]);
  if (have < carriers) throw shortfall();

  // The smallest largest-first prefix covering the carriers and an estimated fee. It grows on
  // demand.
  const reserve = feeRate * estimateFeeMass(Number(outputs) + (autoCoin > 0n ? 1 : 0));
  let count = 0;
  let acc = 0n;
  while (count < candidates.length && acc < carriers + reserve) acc += BigInt(candidates[count++].amount);
  const base = {
    name: form.name.trim(),
    ticker: form.ticker,
    decimals: form.decimals,
    supply: parsed.supply.toString(),
    holders,
    carrier: parsed.carrier.toString(),
    feeRate: feeRate.toString(),
    changeTo: (opts.changeTo ?? maker).toLowerCase(),
    program: form.program === '3x3' ? ('3x3' as const) : ('public-mint' as const),
    ...(form.allowBorrow ? { allowBorrow: true } : {}),
    ...(form.description.trim() ? { description: form.description.trim() } : {}),
    ...(form.icon.trim() ? { icon: form.icon.trim() } : {}),
    ...(form.icon.trim() && (form.imageHash ?? '').trim() ? { imageHash: form.imageHash!.trim().toLowerCase() } : {}),
    ...(form.website.trim() ? { website: form.website.trim() } : {}),
    ...(form.x && socialUrl('x', form.x) ? { x: socialUrl('x', form.x)! } : {}),
    ...(form.telegram && socialUrl('telegram', form.telegram) ? { telegram: socialUrl('telegram', form.telegram)! } : {}),
    network: opts.network,
    ...(curve ? { curve } : {}),
    ...(lock ? { lock } : {}),
  };
  for (;;) {
    let spec: IssueSpec = { ...base, funding: candidates.slice(0, count) };
    try {
      let r = issueRaw(kob, spec);
      const total = (x: IssueResult) => BigInt(x.prep.fee.fee) + BigInt(x.built.fee.fee);
      // The total fee cap (both transactions). A fee above it is rebuilt at lower rates
      // (fee-policy.ts `rebuildToCap`).
      if (opts.fees) {
        const first = spec;
        const out = rebuildToCap(opts.fees.policy, feeRate, { r, spec }, (x) => total(x.r), (rate) => {
          const lowered = { ...first, feeRate: rate.toString() };
          return { r: issueRaw(kob, lowered), spec: lowered };
        });
        r = out.built.r;
        spec = out.built.spec;
      }
      if (opts.fees && opts.feePick) {
        const rate = BigInt(spec.feeRate ?? feeRate);
        rememberFeeChoice(r.prep, describeFee(opts.fees.policy, opts.feePick, rate, BigInt(r.prep.fee.fee)));
        rememberFeeChoice(r.built, describeFee(opts.fees.policy, opts.feePick, rate, BigInt(r.built.fee.fee)));
      }
      return { ...r, spec, fee: total(r), ...(sale ? { sale } : {}) };
    } catch (e) {
      if (e instanceof KobError && /insufficient funds/.test(e.message) && count < candidates.length) {
        count += 1;
        continue;
      }
      if (e instanceof KobError && /insufficient funds/.test(e.message)) throw shortfall();
      throw e;
    }
  }
}

// ----------------------------------------------------------------------------------------- results

/** Where a social account lives: its handle rule and its canonical https:// address. */
const SOCIAL = {
  x: { handle: /^@?([A-Za-z0-9_]{1,15})$/, url: /^https:\/\/(?:www\.)?(?:x|twitter)\.com\/([A-Za-z0-9_]{1,15})\/?$/, base: 'https://x.com/' },
  telegram: { handle: /^@?([A-Za-z0-9_]{5,32})$/, url: /^https:\/\/(?:www\.)?(?:t\.me|telegram\.me)\/([A-Za-z0-9_]{5,32})\/?$/, base: 'https://t.me/' },
} as const;

/**
 * A social account as the registry entry keeps it: its canonical https:// address
 * (`https://x.com/name`, `https://t.me/name`).
 * The input is a handle (`@name`, `name`) or an address of the account. Anything else gives null.
 */
export function socialUrl(kind: 'x' | 'telegram', input: string): string | null {
  const s = input.trim();
  const rule = SOCIAL[kind];
  const m = rule.handle.exec(s) ?? rule.url.exec(s);
  return m ? `${rule.base}${m[1]}` : null;
}

/**
 * The issued token's facts in the registry format (`RegistryTokenEntry`).
 * It has `verified: false` and the pinned template of the issued program (`kcc20-ref-public-mint`
 * or `kcc20-ref-3x3`). It checks that the docs describe this token before handing them out.
 */
export function registryEntryFromIssue(token: IssueToken, docs: IssueDocs): RegistryTokenEntry {
  const e = docs.registryEntry;
  if (e.covenant_id !== token.covenantId || e.ticker !== token.ticker || e.extension_commitment !== token.extensionCommitment) {
    throw new Error('registry entry does not describe the issued token');
  }
  return { ...e, verified: false };
}

/**
 * Whether `built` (a genesis) spends exactly output 0 of `prep`.
 * That is its one input, with that output's amount and script.
 */
export function spendsPreparation(prep: BuiltTx, built: BuiltTx): boolean {
  const i = built.tx.inputs;
  const o = prep.tx.outputs[0];
  return i.length === 1 && i[0]!.transactionId === prep.tx.id && i[0]!.index === 0 && !!o && BigInt(i[0]!.utxo.amount) === BigInt(o.value) && i[0]!.utxo.scriptPublicKey === o.scriptPublicKey;
}

/**
 * The genesis token outputs (outputs `0..n` of `built.tx.id`) as token UTXOs with decoded state,
 * for the token tracker.
 */
export function issuedTokenUtxos(plan: { built: BuiltTx; token: IssueToken }): TokenUtxo[] {
  const { built, token } = plan;
  return token.outputs.map((o) => {
    const state: Kcc20State = {
      amount: o.amount,
      owner: o.owner,
      owner_scheme: o.ownerScheme,
      borrow_scheme: o.borrowScheme,
      borrow_guard: o.borrowGuard,
      extension_commitment: token.extensionCommitment,
    };
    return {
      transactionId: built.tx.id,
      index: o.index,
      amount: built.tx.outputs[o.index].value,
      covenantId: token.covenantId,
      state,
    };
  });
}
