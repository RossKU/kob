// `KobX402Client`, the payer flow.
//
// The steps of one payment are:
// - Send the request and read the 402.
// - Select an offer and derive `requestHash`.
// - Build and sign through `KobWasm`, then preflight.
// - Save the signed artifact.
// - Retry with `PAYMENT-SIGNATURE`.
// - Verify `PAYMENT-RESPONSE` and return the response.
//
// Retry is set by `retry` and described in docs/spec/x402-retry.md. By default a payment makes 3
// attempts with 4 re-sends each, with backoff and jitter. The deadline is the shorter of 120 s and
// the offer's `maxTimeoutSeconds`. The outcome decides what happens next:
// - An unknown outcome (no answer, timeout, 5xx, `settlement_pending`) re-sends the same stored
//   artifact. It has the same payment id and the same transaction, so the merchant and the
//   facilitator answer it from memory. A payment that went through is found and never paid again.
// - A failure that left the payer's funds where they were (`order_conflict`, a transaction the
//   node refused, an expired authorization) rebuilds the payment. It gets a fresh chain context
//   and quote, a fresh payment id, and the limits, `approve` and the preflight run again.
// - Every attempt spends the payment's anchor, an input of the first attempt that the payer owns.
//   So two attempts of one payment can never both be accepted.
// - Anything else stops.
//
// Safety properties:
// - Redirects are rejected on both requests, and the effective URL must equal the requested URL.
//   A signed `PAYMENT-SIGNATURE` is never forwarded to a redirect target.
// - `requestHash` is derived locally from the request the client itself sends, never taken from
//   the server.
// - The retry of one payment stays inside its own `paidFetch`. A new `fetch()` does not sign a
//   second, independent payment for the same resource while an earlier artifact is still live,
//   because the merchant may already hold it. The caller opts in with `allowResign`, and the client
//   then revokes the earlier artifact first. Paid requests for one resource run one at a time in
//   a client.
// - Nothing is paid without a spend authorisation (binding 1.0.0, "Retry and signer policy").
//   An unattended payment needs a complete funding policy in `policy`: the funding source, the
//   HTTP origins, the recipients and the offer kinds, plus a per-asset `capabilities.maxAmount`
//   ceiling. Anything less, a ceiling alone included, is paid only when the `approve` hook says yes
//   to the cost of the built payment. Every list the policy pins is enforced either way. A swap is
//   never built without a `maxPay` bound for the pay asset it spends.
// - The origin and the resource are those of the actual request URL. A 402 whose `resource.url`
//   names another resource is refused.
// - The KAS a payer funds into a merchant token output (the "carrier") is capped by
//   `maxCarrierSompi`, default 2 KAS.
// - The signed artifact is durably recorded before it is disclosed, so a crash cannot lose a
//   payment the merchant may already hold. `revoke(paymentId)` invalidates it by spending one of
//   its inputs back to the payer.
// - `PAYMENT-RESPONSE` must show success, the transaction id the client itself signed, and the
//   accepted amount.
//
// Intent offers (`kob-intent-v1`, x402-swap-and-pay.md 17) have the payer sign one transaction,
// the creation of a router intent. The terms of the intent (`intentTerms`, held to the `maxPay`
// bound of the pay asset) are its worst case. The facilitator broadcasts the creation and
// executes the intent. The settlement names the execution in `transaction` and the creation in
// `extensions.kob.intent.creation`, which must be the transaction the client signed. A creation is
// only ever re-sent, on an unknown outcome, `settlement_pending` or `intent_not_executable`. It is
// never re-signed. A dead intent is the payer's to cancel, with `cancelIntent` and the stored
// `ArtifactRecord.intent` handle, or the facilitator's to expire (docs/spec/x402-retry.md
// section 5).

import { randomBytes } from 'node:crypto';
import { canonicalJson, httpRequestHash, normalizeBody, normalizeMethod, normalizeUrl, requirementsHash } from './canonical.ts';
import { KobX402Error } from './errors.ts';
import { decodePaymentResponse, encodePaymentSignature } from './headers.ts';
import { isRecord, payableAssets, rankOffers, parsePaymentRequired } from './offers.ts';
import type { PayerCapabilities, SelectedOffer } from './offers.ts';
import { MemoryArtifactStore } from './artifact-store.ts';
import { assertSecureUrl } from './url-policy.ts';
import { startDeadline, type Deadline } from './deadline.ts';
import type { ArtifactRecord, ArtifactStore } from './artifact-store.ts';
import type { FetchedInvoice, InvoiceClient } from './invoice.ts';
import type {
  InputSignature,
  IntentHandle,
  IntentOptions,
  IntentPayRequest,
  IntentPayResult,
  KobWasm,
  PayRequest,
  PayResult,
  SignRequest,
  SwapQuote,
  TokenSpec,
  TokenUtxoJson,
} from './wasm.ts';
import { resolveFeeRate, withFeeFloorAsync, type FeeRateSource } from './fee.ts';
import { backoffMs, classifyFailure, classifyStatus, outpointKey, retryDeadline, retryPolicy } from './retry.ts';
import type { AttemptSummary, RetryOptions, RetryPolicy, RetryStep } from './retry.ts';
import {
  BINDING_INTENT,
  HEADER_PAYMENT_REQUIRED,
  HEADER_PAYMENT_RESPONSE,
  HEADER_PAYMENT_SIGNATURE,
  PAYMENT_IDENTIFIER_KEY,
  X402_VERSION,
} from './types.ts';
import type {
  Custody,
  KaspaFailure,
  NetworkId,
  OfferKind,
  PayerUtxo,
  PaymentIdentifierExtension,
  PaymentPayload,
  PaymentRequired,
  PaymentRequirements,
  Resource,
  SettlementResponse,
} from './types.ts';

const MAX_BODY_BYTES = 1024 * 1024;
/** Default authorization lifetime of a native / kcc20 payment. */
export const DEFAULT_AUTH_TTL_SECONDS = 600;
const HEX64 = /^[0-9a-f]{64}$/;

/** What a `ChainContextProvider` is asked to load for one payment. */
export interface ChainContextQuery {
  payerAddress: string;
  network: NetworkId;
  kind: OfferKind;
  /** Merchant asset of the offer. */
  asset: string;
  /** Amount the merchant is offered (sompi or token base units). */
  amount: string;
  /** Swap-and-pay and its intent mode: the asset the payer pays with (a covenant id, or `KAS`). */
  payAsset?: string;
}

/** The payer's spendable chain state for one payment. */
export interface ChainContext {
  /** P2PK KAS UTXOs of the payer. */
  utxos: PayerUtxo[];
  /**
   * The payer's token UTXOs, as kob-protocol `TokenUtxo` JSON. They hold the KCC-20 token of a
   * kcc20 offer, or the pay asset of a swap (a KCC-20 or a KRON token).
   */
  tokenUtxos?: TokenUtxoJson[];
  /** Swap-and-pay: the orders to fill (kob-x402 `Quote` JSON), from the order source or indexer. */
  quote?: SwapQuote;
  virtualDaaScore?: string;
}

/** Where the payer's spendable chain state comes from (see `rpcContextProvider` in kaspa.ts). */
export interface ChainContextProvider {
  load(query: ChainContextQuery): Promise<ChainContext>;
}

/** The `fetch` signature the client uses, so a caller can inject its own. */
export type FetchLike = (input: string, init?: RequestInit) => Promise<Response>;

/** Options of a paid request. They are the standard `RequestInit` plus two overrides. */
export interface PaidFetchInit extends RequestInit {
  /** Use this `payment-identifier` id instead of a fresh random one. */
  paymentId?: string;
  /**
   * Override the derived request fingerprint (32-byte hex). Use only when the server fingerprints
   * differently.
   */
  requestHash?: string;
}

/**
 * A wallet that signs the inputs of an unsigned payment (kcc20 and swap-and-pay), such as KasWare.
 */
export interface WalletSigner {
  /** The wallet's x-only public key (64 hex), the owner of the payer's KAS and token UTXOs. */
  publicKey: string;
  signInputs(requests: SignRequest[]): Promise<InputSignature[]>;
}

/** Options of a `KobX402Client`. */
export interface KobX402ClientOptions {
  wasm: KobWasm;
  network: NetworkId;
  payerAddress: string;
  /**
   * Local signing keys (32-byte hex secret keys). Dev-key mode supports every profile and `revoke`.
   */
  privateKeys?: string[];
  /**
   * Wallet mode, instead of `privateKeys`. kcc20 and swap-and-pay payments are built unsigned, the
   * wallet signs, and only signatures come back. A native KAS payment also signs the
   * request-authorization digest with the funding key, which wallets do not offer, so native
   * offers need `privateKeys`.
   */
  wallet?: WalletSigner;
  /**
   * Payer-pinned token allowlist for kcc20 / swap payments (default: the tokens the offer names).
   */
  tokens?: TokenSpec[];
  context: ChainContextProvider;
  /** What the payer holds and accepts. The network is the client's own. */
  capabilities?: Omit<PayerCapabilities, 'network'>;
  store?: ArtifactStore;
  fetch?: FetchLike;
  now?: () => number;
  newPaymentId?: () => string;
  /** Submits a signed safe-JSON transaction, for `revoke`. See `rpcSubmitter`. */
  submit?: (safeJsonTx: string) => Promise<string>;
  maxFeeSompi?: string;
  /**
   * Fee rate of the payer's transactions (payments and revokes), in sompi per gram. It can be a
   * function that is asked before each transaction, for a dynamic fee policy such as
   * `feeRateFromEstimate(await rpc.getFeeEstimate(), 'high')`. A merchant's request waits for the
   * payment. Undefined means the builders' relay floor. A payment that cannot be built at the rate
   * is retried once at `feeRateFloor`. That happens when its fee is above `maxFeeSompi` or the
   * funds fall short of the dearer fee. So an estimate never makes a payable payment impossible.
   */
  feeRate?: FeeRateSource;
  /**
   * The rate a payment is retried at when it cannot be built at `feeRate`. Default: the relay
   * floor.
   */
  feeRateFloor?: number;
  /**
   * Swap-and-pay: the most one payment may spend of each pay asset. `KAS` is in sompi, fee
   * included, and a token covenant id is in its base units. A swap pays only with an asset named
   * here, the first of the offer's pay assets that the payer can pay and that has a bound. The
   * builder and the preflight enforce the bound. It is required for a swap unless `approve` says
   * yes.
   */
  maxPay?: Record<string, string>;
  /**
   * KAS-only shorthand for `maxPay: { KAS: ... }` in sompi. It bounds a swap that pays with KAS
   * and is never read in the units of a token.
   */
  maxPayAmount?: string;
  /**
   * Most KAS (sompi) the payer will fund into a merchant token output or its own token change.
   * The default is 200000000, which is 2 KAS. The wasm builder and the preflight both enforce it.
   * An offer above it is refused before anything is signed.
   */
  maxCarrierSompi?: string;
  /**
   * Intent offers (`kob-intent-v1`): the terms of the router intent the payer signs, which are its
   * worst case. The terms are `maxSell` units of a token pay asset, or `maxPay` plus `maxExtra`
   * sompi of KAS at the quotes of the asks. They may also set the actor, `lockAmount`,
   * `keeperValue` and `expiresInMs`. The default `expiresInMs` is 5 min. It is at most the offer's
   * `maxTimeoutSeconds`, and for an invoice never past its expiry.
   *
   * The intent program lets the executor keep what the orders release beyond the merchant's
   * amount. So the worst case is what the payer may really pay, and the terms should be close to
   * the book's price. Without this hook, or when it returns `undefined`, intent offers are not
   * paid. The worst case must also be within the `maxPay` bound of the pay asset. That is checked
   * after the build and by the preflight. The fee rate is the client's (`feeRate`).
   *
   * `maxExtra` is a single cap. Whoever executes the intent may keep up to `maxExtra` of the
   * payer's KAS, so set it tight. Left out, it defaults to what the shape of the actor needs plus
   * 0.02 KAS. That covers the merchant's carrier, the fillers of the shape and the fee of the
   * execution at 5 times `feeRate`.
   */
  intentTerms?: (request: IntentTermsRequest) => IntentPayTerms | undefined | Promise<IntentPayTerms | undefined>;
  /**
   * The payer's funding policy (binding 1.0.0), which says what an unattended client may pay.
   * Each list that is set is enforced on every payment, `approve` or not. A request to an origin
   * outside `allowedOrigins` is refused before anything is sent. An offer to another recipient or
   * of another kind is skipped. A payment is authorised without asking only when the policy is
   * complete (`fundingSource`, `allowedOrigins`, `allowedPayTo` and `allowedKinds` all set) and
   * its merchant asset has a `capabilities.maxAmount` ceiling. Otherwise `approve` decides, and
   * the reason is `incomplete_policy`.
   */
  policy?: FundingPolicy;
  /**
   * Spend policy hook (user or agent policy), the explicit authorization callback. A payment is
   * authorised without asking only when the funding policy (`policy`) is complete and its merchant
   * asset has an explicit `capabilities.maxAmount` ceiling. Anything else is refused unless this
   * hook returns true. The hook is asked after the payment is built and preflighted, with what it
   * costs (`cost`), and before anything is stored or sent. A swap always needs a `maxPay` bound
   * for its pay asset. Without one it is not built, whatever this hook says.
   */
  approve?: (request: PaymentApproval) => boolean | Promise<boolean>;
  /**
   * Re-signing policy. An artifact for the same url and method is live while it is signed,
   * pending, or rejected but not revoked and not expired. While one is live, a new `fetch` refuses
   * to sign a second independent payment, because the merchant that rejected or stalled the first
   * may already have broadcast it. When this hook returns true, the client first revokes the live
   * artifacts, which needs `privateKeys` and `submit`. It signs anew only when every revoke was
   * submitted.
   */
  allowResign?: (prior: ArtifactRecord[]) => boolean | Promise<boolean>;
  /**
   * End a merchant request, the read of its body included, that has not finished after this many
   * ms (default 30000; 0 disables).
   */
  requestTimeoutMs?: number;
  /**
   * Lifetime of the authorization a native or kcc20 payment signs, in seconds (default 600). A
   * merchant may advertise a `maxTimeoutSeconds` of decades, and a signed payment stays spendable
   * by whoever holds it until it is accepted. So the payer signs the shorter of this and the
   * offer's `maxTimeoutSeconds`. Swap-and-pay signs 60 s.
   */
  authorizationTtlSeconds?: number;
  /** Allow plain http to a host that is not loopback, such as a private network. Default false. */
  allowInsecureHttp?: boolean;
  /**
   * Retry of a payment that failed or whose outcome is unknown. The default is
   * `{ attempts: 3, resends: 4 }`, and `false` means one attempt and no re-send. See
   * `RetryOptions` and docs/spec/x402-retry.md. An unknown outcome re-sends the same signed
   * artifact. A failure that left the payer's funds where they were rebuilds the payment, with a
   * fresh quote and limits, and `approve` and the preflight run again. The anchor input is spent
   * by every attempt. A refusal stops. A caller-chosen `paymentId` names the first attempt, and a
   * rebuilt attempt takes a fresh id from `newPaymentId`.
   */
  retry?: RetryOptions | false;
}

/** Where a client's payments come from, its local keys (`privateKeys`) or a wallet signer. */
export type FundingSource = 'local-keys' | 'wallet';

/**
 * The payer's funding policy (`KobX402ClientOptions.policy`). It is complete when every field is
 * set, and then a payment within a `capabilities.maxAmount` ceiling is paid unattended. The
 * ceiling itself stays in `capabilities.maxAmount`.
 */
export interface FundingPolicy {
  /** The funding source the client must be configured with (a mismatch refuses the client). */
  fundingSource?: FundingSource;
  /**
   * The HTTP origins (`https://host[:port]`) this client pays. Plain http is allowed only where
   * the client allows it. The origin comes from the actual request URL, for an invoice its pay
   * URL, and never from the 402.
   */
  allowedOrigins?: readonly string[];
  /** The merchant addresses (`payTo`) this client pays. */
  allowedPayTo?: readonly string[];
  /** The offer kinds this client pays (`native`, `kcc20`, `swap`, `intent`). */
  allowedKinds?: readonly OfferKind[];
}

/** What `intentTerms` is asked about. */
export interface IntentTermsRequest {
  offer: SelectedOffer;
  /** The asset the intent pays with (`KAS` or a token covenant id). */
  payAsset: string;
  /** The payer's `maxPay` bound for `payAsset`. The worst case may not exceed it. */
  bound: string;
  /** The paid resource (`METHOD url`), or the invoice's pay URL. */
  url: string;
  method: string;
}

/**
 * The terms of an intent the payer signs (`IntentOptions` without the fee rate, which is the
 * client's).
 */
export type IntentPayTerms = Omit<IntentOptions, 'feeRate'>;

/** What the `approve` hook is asked to authorise. */
export interface PaymentApproval {
  offer: SelectedOffer;
  url: string;
  method: string;
  /**
   * Why no explicit authorisation covers the offer. The reasons are no `capabilities.maxAmount`
   * ceiling for its asset, none for the KAS it takes, or a funding `policy` that is not complete.
   */
  reasons: ('no_spend_cap' | 'no_kas_cap' | 'incomplete_policy')[];
  /** What the built (not yet stored or sent) payment costs. */
  cost: PaymentCost;
  /**
   * Attempt number, 1 for the first. It is higher when a retry rebuilt the payment after the
   * attempt `replaces` failed. Every rebuilt attempt is asked again at its own cost, because a
   * fresh quote may cost more. Its anchor input makes it exclude the attempts before it.
   */
  attempt: number;
  replaces?: string;
}

/** What a built payment costs the payer. */
export interface PaymentCost {
  /** What the merchant receives (`KAS` in sompi, a token in base units). */
  asset: string;
  amount: string;
  /**
   * Swap-and-pay: the asset the payer pays with and the units of it the payer gives up, which is
   * sompi including the fee for KAS. An intent: its worst case, meaning the units it may sell or
   * the KAS it locks plus the creation fee, which the executor may take.
   */
  payAsset?: string;
  payerSpent?: string;
  /** The network fee of the payment transaction, in sompi. */
  feeSompi: string;
  /**
   * KAS (sompi) the payer funds into the merchant's token output. It is 0 unless a token is paid.
   */
  carrierSompi: string;
  /**
   * Everything the payment takes from the payer's KAS, in sompi. That is the amount of a native
   * payment, the carrier and the fee, and the whole cost of a swap paid with KAS. The KAS ceiling
   * is checked against it.
   */
  kasSpent: string;
}

export interface PaymentReceipt {
  paymentId: string;
  /** The transaction the client signed. For an intent payment it is the creation. */
  transactionId: string;
  /**
   * The transaction that paid the merchant, as the settlement names it. For an intent, the
   * execution.
   */
  settledTransaction: string;
  /**
   * Intent payments: the intent the creation made, which `cancelIntent` and `expireIntent` take.
   */
  intent?: IntentHandle;
  amount: string;
  asset: string;
  network: string;
  kind: OfferKind;
  settlement: SettlementResponse;
  /** Signed attempts, where 1 means the first one paid, and re-sends over all of them. */
  attempts: number;
  resends: number;
  /** Payment ids of the earlier attempts, which are `superseded` in the store. */
  superseded: string[];
}

/** The receipt of an invoice payment (`payInvoice`). */
export interface InvoicePaymentReceipt extends PaymentReceipt {
  invoiceId: string;
  /** Index of the paid entry in the invoice's `accepts`. */
  acceptIndex: number;
}

/** Options of `payInvoice`. */
export interface PayInvoiceOptions {
  /**
   * Pay this entry of the invoice's `accepts`. Default: the best one this payer can pay, ranked as
   * for a 402.
   */
  acceptIndex?: number;
  /**
   * `payment-identifier` id of the first attempt. Default: a fresh random one, and so for a rebuilt
   * attempt.
   */
  paymentId?: string;
}

/** The response of a paid request and, when a payment was made, its receipt. */
export interface PaidFetchResult {
  response: Response;
  /** Present when a payment was made. */
  payment?: PaymentReceipt;
}

function newId(): string {
  return randomBytes(24).toString('base64url');
}

function lc(s: string | undefined): string {
  return (s ?? '').toLowerCase();
}

/**
 * The payer client. It pays a 402 or an invoice from its own keys or wallet, under the limits of
 * its options.
 */
export class KobX402Client {
  #o: KobX402ClientOptions;
  #store: ArtifactStore;
  #fetch: FetchLike;
  #now: () => number;
  #retry: RetryPolicy;
  /** Paid requests in flight per `METHOD url`, one at a time per resource. */
  #locks = new Map<string, Promise<void>>();
  /** `policy.allowedOrigins`, normalized. `undefined` means not pinned. */
  #origins: Set<string> | undefined;
  /** The deadline of each merchant response, which also bounds the read of its body. */
  #deadlines = new WeakMap<Response, Deadline>();

  constructor(options: KobX402ClientOptions) {
    if (!options.privateKeys?.length && !options.wallet) throw new KobX402Error('bad_request', 'privateKeys or a wallet signer is required');
    for (const [asset, v] of Object.entries({ ...(options.maxPay ?? {}), ...(options.maxPayAmount !== undefined ? { 'maxPayAmount (KAS)': options.maxPayAmount } : {}) })) {
      if (typeof v !== 'string' || !/^(0|[1-9][0-9]{0,19})$/.test(v)) throw new KobX402Error('bad_request', `maxPay bound for ${asset} must be a decimal integer string`);
    }
    try {
      this.#retry = retryPolicy(options.retry);
    } catch (e) {
      throw new KobX402Error('bad_request', (e as Error).message);
    }
    this.#origins = checkPolicy(options);
    this.#o = options;
    this.#store = options.store ?? new MemoryArtifactStore();
    this.#now = options.now ?? Date.now;
    const f = options.fetch ?? (globalThis.fetch as FetchLike | undefined);
    if (!f) throw new KobX402Error('unsupported', 'no fetch implementation available');
    this.#fetch = f;
  }

  get store(): ArtifactStore {
    return this.#store;
  }

  /** `fetch` with automatic payment. It returns the merchant's response. */
  async fetch(url: string, init: PaidFetchInit = {}): Promise<Response> {
    return (await this.paidFetch(url, init)).response;
  }

  /**
   * `fetch` with automatic payment. It returns the response and the receipt of any payment made.
   */
  async paidFetch(url: string, init: PaidFetchInit = {}): Promise<PaidFetchResult> {
    const { paymentId: idOverride, requestHash: hashOverride, ...rest } = init;
    const expectedHref = normalizeUrl(url);
    assertSecureUrl(expectedHref, 'the resource URL', this.#o.allowInsecureHttp === true);
    // The origin is the actual request URL's. It is checked against the policy before anything is
    // sent.
    this.#assertOrigin(expectedHref, 'the resource URL');
    const method = normalizeMethod(rest.method);
    const bodyBytes = requestBody(rest.body);
    const baseInit: RequestInit = { ...rest, redirect: 'error' };

    const first = await this.#send(expectedHref, baseInit, 'payment challenge', false);
    if (first.status !== 402) return { response: first };

    const pr = await this.#readPaymentRequired(first);
    assertResource(pr, expectedHref);
    const caps: PayerCapabilities = { ...(this.#o.capabilities ?? {}), network: this.#o.network };
    const ranked = rankOffers(pr, caps);
    if (ranked.length === 0) throw new KobX402Error('no_acceptable_offer', 'the 402 has no Kaspa exact offer this payer can pay');
    const candidates = this.#candidates(ranked, caps);

    // One paid request per resource at a time. The in-flight check and the signing are not
    // interleaved with another call's.
    return this.#exclusive(`${method} ${expectedHref}`, async () => {
      await this.#guardResign(expectedHref, method);

      // Each candidate is built and preflighted first, because its cost is known only then. One
      // that no explicit ceiling covers is paid only when `approve` says yes to that cost. A
      // refused build is discarded, never stored and never sent.
      const chosen = await this.#choose(candidates, ranked.length - candidates.length, {
        pr,
        caps,
        url: expectedHref,
        method,
        ...(idOverride !== undefined ? { idOverride } : {}),
        requestHash: (offer) => (hashOverride ? lc(hashOverride) : httpRequestHash(method, expectedHref, normalizeBody(bodyBytes), requirementsHash(offer.requirements))),
      });
      const { offer, paymentId, reqHash, built, anchor } = chosen;

      // Durable before disclosure. A failure here aborts the payment, because nothing has been
      // sent.
      const record = this.#record(offer, paymentId, reqHash, built, expectedHref, method, { attempt: 1, ...(anchor ? { anchor } : {}) });
      await this.#store.save(record);

      const out = await this.#settleWithRetry(record, { offer, reasons: chosen.reasons, pr, caps, url: expectedHref, method }, this.#httpSend(baseInit));
      return { response: out.response as Response, payment: out.receipt };
    });
  }

  /**
   * The first of `candidates` (best first) that can be built and is authorised. It is built and
   * preflighted, then held to the KAS ceiling and `approve`. An intent offer needs `intentTerms`
   * first. Nothing is stored or sent here.
   */
  async #choose(
    candidates: { offer: SelectedOffer; reasons: PaymentApproval['reasons'] }[],
    refusedBefore: number,
    s: {
      pr: PaymentRequired;
      caps: PayerCapabilities;
      url: string;
      method: string;
      idOverride?: string;
      requestHash: (offer: SelectedOffer) => string;
      /** Invoices: the intent's lifetime never runs past the invoice's expiry. */
      intentLifetimeCapMs?: number;
    },
  ): Promise<{ offer: SelectedOffer; reasons: PaymentApproval['reasons']; paymentId: string; reqHash: string; built: PayResult; anchor: string | undefined }> {
    let refused = refusedBefore;
    for (const { offer, reasons } of candidates) {
      if (reasons.length > 0 && !this.#o.approve) {
        refused++;
        continue;
      }
      let terms: IntentPayTerms | undefined;
      if (offer.kind === 'intent') {
        terms = await this.#intentTerms(offer, s.url, s.method);
        if (!terms) {
          refused++;
          continue;
        }
      }
      const paymentId = s.idOverride ?? (this.#o.newPaymentId ?? newId)();
      if (!/^[A-Za-z0-9_-]{16,128}$/.test(paymentId)) throw new KobX402Error('bad_request', 'payment id must match ^[A-Za-z0-9_-]{16,128}$');
      const reqHash = s.requestHash(offer);
      if (!HEX64.test(reqHash)) throw new KobX402Error('bad_request', 'requestHash must be 32-byte hex');
      const extensions = paymentIdentifierExtensions(s.pr, paymentId);
      const args: BuildArgs = { offer, requestHash: reqHash, paymentId, extensions, resource: s.pr.resource };
      if (terms) args.terms = terms;
      if (s.intentLifetimeCapMs !== undefined) args.intentLifetimeCapMs = s.intentLifetimeCapMs;
      const { built, payerOwned } = await this.#buildPayment(args);
      if (!(await this.#authorized(offer, [...reasons], built, s.caps, s.url, s.method, 1))) {
        refused++;
        continue;
      }
      // The anchor is the first input the payer owns, and every rebuilt attempt of this payment
      // must spend it too. An intent creation is only ever re-sent, never rebuilt, so it has none.
      const anchor = offer.kind === 'intent' ? undefined : built.consumed.map(outpointKey).find((k) => payerOwned.has(k));
      return { offer, reasons, paymentId, reqHash, built, anchor };
    }
    throw new KobX402Error(
      'spend_not_authorized',
      `${refused} offer(s) could be paid but none is authorised: set capabilities.maxAmount for the merchant asset and maxPay for the pay asset of a swap (and intentTerms for an intent offer), or provide an approve policy`,
    );
  }

  /** The payer's terms for an intent offer (`intentTerms`), or `undefined` when it is not paid. */
  async #intentTerms(offer: SelectedOffer, url: string, method: string): Promise<IntentPayTerms | undefined> {
    const payAsset = offer.payAsset;
    const bound = payAsset === undefined ? undefined : this.#payBound(payAsset);
    if (!this.#o.intentTerms || payAsset === undefined || bound === undefined) return undefined;
    const t = await this.#o.intentTerms({ offer, payAsset, bound, url, method });
    return t ?? undefined;
  }

  /**
   * Pays a fetched invoice (`fetchInvoice`) through its facilitator (`invoices`, endpoint
   * `POST /invoices/<id>/pay`). The best entry of its `accepts` that this payer can pay, or
   * `opts.acceptIndex`, is built exactly as for a 402 with the invoice id as the request hash. It
   * is held to the same limits (`capabilities.maxAmount`, `maxPay`, `approve`, `intentTerms` and
   * the preflight). The lifetime of an intent never runs past the invoice's expiry.
   *
   * The signed payment is stored before it is submitted. It is re-sent while its outcome is
   * unknown (`settlement_pending`, `invoice_pending`, no answer, a 5xx). It is rebuilt after a
   * failure that released its inputs, anchored as for a 402, and never for an intent creation.
   *
   * The settlement is verified. It must show success for exactly the signed transaction, and for
   * an intent the creation in `extensions.kob.intent.creation` and the execution in
   * `transaction`. It must also show the entry's amount and network, and for a kcc20 entry the
   * custody class.
   *
   * A refusal (`invoice_paid`, `invoice_expired`) throws `payment_failed`. A payment still pending
   * at the end of the retry, such as an intent the facilitator is still executing, throws
   * `payment_pending`. Follow it with `invoices.status` or `awaitPaid`.
   *
   * Paid invoices of one URL run one at a time in a client. A new call refuses to sign while an
   * earlier artifact for the invoice is live, with `allowResign` as for a 402.
   */
  async payInvoice(invoice: FetchedInvoice, invoices: InvoiceClient, opts: PayInvoiceOptions = {}): Promise<InvoicePaymentReceipt> {
    if (!HEX64.test(invoice.id)) throw new KobX402Error('bad_request', 'not an invoice id');
    if (!(invoice.expiresAtMs > this.#now())) throw new KobX402Error('invalid_payment_required', 'the invoice has expired', { diagnostic: 'invoice_expired' });
    if (invoice.invoice.network !== this.#o.network) throw new KobX402Error('no_acceptable_offer', `the invoice is for ${invoice.invoice.network}, this payer pays on ${this.#o.network}`);
    const url = invoice.payUrl;
    const method = 'POST';
    assertSecureUrl(url, 'the invoice pay URL', this.#o.allowInsecureHttp === true);
    this.#assertOrigin(url, 'the invoice pay URL');
    const pr: PaymentRequired = { x402Version: X402_VERSION, resource: { url }, accepts: invoice.invoice.accepts };
    const caps: PayerCapabilities = { ...(this.#o.capabilities ?? {}), network: this.#o.network };
    const ranked = rankOffers(pr, caps).filter((o) => opts.acceptIndex === undefined || o.index === opts.acceptIndex);
    if (ranked.length === 0) throw new KobX402Error('no_acceptable_offer', 'the invoice has no entry this payer can pay');
    const candidates = this.#candidates(ranked, caps);
    return this.#exclusive(`${method} ${url}`, async () => {
      await this.#guardResign(url, method);
      const chosen = await this.#choose(candidates, ranked.length - candidates.length, {
        pr,
        caps,
        url,
        method,
        ...(opts.paymentId !== undefined ? { idOverride: opts.paymentId } : {}),
        requestHash: () => invoice.id,
        intentLifetimeCapMs: invoice.expiresAtMs - this.#now(),
      });
      const { offer, paymentId, reqHash, built, anchor } = chosen;
      // Durable before disclosure. A failure here aborts the payment, because nothing has been
      // sent.
      const record = this.#record(offer, paymentId, reqHash, built, url, method, { attempt: 1, ...(anchor ? { anchor } : {}) });
      await this.#store.save(record);
      const out = await this.#settleWithRetry(record, { offer, reasons: chosen.reasons, pr, caps, url, method }, this.#invoiceSend(invoices, invoice.id));
      return { ...out.receipt, invoiceId: invoice.id, acceptIndex: offer.index };
    });
  }

  /**
   * Re-sends a stored artifact without signing again, for crash recovery or after a
   * `payment_pending` error. The merchant's idempotency (payment id and request hash) returns the
   * settlement of that very transaction. `init` must be the same request the artifact was signed
   * for (method and body), and the request hash is re-derived and must match. While the outcome
   * stays unknown the artifact is re-sent within the `retry` bounds. It is never rebuilt here. A
   * failed artifact is reported, and a new `fetch` pays anew.
   */
  async resume(paymentId: string, init: RequestInit = {}): Promise<PaidFetchResult> {
    const peek = await this.#store.load(paymentId);
    if (!peek) throw new KobX402Error('bad_request', `no artifact ${paymentId}`, { paymentId });
    return this.#exclusive(`${peek.method} ${peek.url}`, async () => {
      const rec = await this.#store.load(paymentId);
      if (!rec) throw new KobX402Error('bad_request', `no artifact ${paymentId}`, { paymentId });
      if (rec.status === 'settled' || rec.status === 'revoked' || rec.status === 'superseded') {
        throw new KobX402Error('bad_request', `the payment is already ${rec.status}`, { paymentId });
      }
      if (rec.expiresAtMs <= this.#now()) throw new KobX402Error('bad_request', 'the artifact authorization has expired; call fetch again to re-quote and re-sign', { paymentId });
      const hash = httpRequestHash(normalizeMethod(init.method), rec.url, normalizeBody(requestBody(init.body)), requirementsHash(rec.paymentPayload.accepted));
      if (hash !== rec.requestHash) throw new KobX402Error('bad_request', 'this request is not the one the artifact was signed for', { paymentId });
      const out = await this.#settleWithRetry(rec, { url: rec.url, method: rec.method }, this.#httpSend({ ...init, redirect: 'error' }));
      return { response: out.response as Response, payment: out.receipt };
    });
  }

  /**
   * Discloses `record` through `send`, which is the paid HTTP request or the pay endpoint of an
   * invoice, and follows the outcome. It re-sends while the outcome is unknown. It rebuilds the
   * payment after a failure that left the payer's funds where they were, when the offer context is
   * given and never for an intent creation. Otherwise it stops. The retry policy and the deadline
   * bound it. The deadline is the shorter of the budget and the offer's `maxTimeoutSeconds`, and
   * an intent's is also bound by its own expiry.
   */
  async #settleWithRetry(
    first: ArtifactRecord,
    s: {
      url: string;
      method: string;
      offer?: SelectedOffer;
      reasons?: PaymentApproval['reasons'];
      pr?: PaymentRequired;
      caps?: PayerCapabilities;
      resource?: Resource;
    },
    send: SendOnce,
  ): Promise<{ receipt: PaymentReceipt; response?: Response }> {
    const policy = this.#retry;
    const intent = first.kind === 'intent';
    let deadline = retryDeadline(policy, this.#now(), first.paymentPayload.accepted.maxTimeoutSeconds);
    // An intent is executed until its deadline (the authorization's expiry) at most. A re-send
    // after it is pointless.
    if (intent) deadline = Math.min(deadline, first.expiresAtMs);
    const done: AttemptSummary[] = [];
    let record = first;
    let sends = 0;
    let resends = 0;
    let totalResends = 0;
    for (;;) {
      sends++;
      const out = await send(record);
      if (out.ok) {
        const superseded = done.map((a) => a.paymentId);
        for (const id of superseded) await this.#mark(id, { status: 'superseded', note: `attempt ${record.paymentId} settled and spent the anchor ${record.anchor ?? ''}` });
        const p = out.receipt;
        p.attempts = done.length + 1;
        p.resends = totalResends;
        p.superseded = superseded;
        return out;
      }
      const current: AttemptSummary = { paymentId: record.paymentId, transactionId: record.transactionId, outcome: out.outcome, sends };
      const giveUp = (why?: string): KobX402Error => {
        const e = out.error;
        if (done.length > 0 || sends > 1) {
          e.attempts = [...done, current];
          if (why) e.message = `${e.message} (${why})`;
        }
        if (intent && record.intent) e.intent = record.intent;
        return e;
      };
      if (out.step === 'stop') throw giveUp();
      if (out.step === 'resend') {
        if (resends >= policy.resends) throw giveUp(`gave up after ${sends} send(s) of attempt ${done.length + 1}`);
        const wait = backoffMs(policy, resends + 1, policy.random());
        if (this.#now() + wait >= deadline) throw giveUp('the retry deadline passed');
        resends++;
        totalResends++;
        await policy.sleep(wait);
        continue;
      }
      // Rebuild. A second intent creation would be a second intent, so an intent creation is never
      // rebuilt. The payer cancels the dead intent or the facilitator expires it. Any other payment
      // gets a new attempt anchored to the first one, and only with the offer context of a fresh
      // payment.
      if (intent) throw giveUp('an intent creation is re-sent, never re-signed: cancel the intent (cancelIntent with its handle) or let it expire');
      if (!s.offer || !s.pr || !s.caps || !s.reasons) throw giveUp();
      const n = done.length + 1;
      if (n >= policy.attempts) throw giveUp(`gave up after ${n} attempt(s)`);
      if (!record.anchor) throw giveUp('the first attempt spends no input of the payer, so it is never rebuilt');
      const wait = backoffMs(policy, n, policy.random());
      if (this.#now() + wait >= deadline) throw giveUp('the retry deadline passed');
      done.push(current);
      await policy.sleep(wait);
      try {
        record = await this.#rebuild(record, n + 1, { ...s, offer: s.offer, pr: s.pr, caps: s.caps, reasons: s.reasons });
      } catch (e) {
        // The rebuild was refused (the anchor is spent, a limit, approve or the preflight). Nothing
        // more was sent.
        if (e instanceof KobX402Error) e.attempts = [...done];
        throw e;
      }
      sends = 0;
      resends = 0;
    }
  }

  /**
   * The next attempt of a payment whose attempt `prev` failed. It has a fresh chain context and
   * quote and a fresh payment id. The payer's limits, `approve` and the preflight run again, and
   * the payment's anchor is spent, or nothing is sent.
   */
  async #rebuild(
    prev: ArtifactRecord,
    attempt: number,
    s: { url: string; method: string; offer: SelectedOffer; reasons: PaymentApproval['reasons']; pr: PaymentRequired; caps: PayerCapabilities },
  ): Promise<ArtifactRecord> {
    const paymentId = (this.#o.newPaymentId ?? newId)();
    if (!/^[A-Za-z0-9_-]{16,128}$/.test(paymentId)) throw new KobX402Error('bad_request', 'payment id must match ^[A-Za-z0-9_-]{16,128}$');
    const extensions = paymentIdentifierExtensions(s.pr, paymentId);
    const args: BuildArgs = { offer: s.offer, requestHash: prev.requestHash, paymentId, extensions, resource: s.pr.resource };
    if (prev.anchor !== undefined) args.anchor = prev.anchor;
    const { built } = await this.#buildPayment(args);
    if (!(await this.#authorized(s.offer, [...s.reasons], built, s.caps, s.url, s.method, attempt, prev.paymentId))) {
      throw new KobX402Error('spend_not_authorized', `the retry of ${prev.paymentId} (attempt ${attempt}) is not authorised at its new cost; nothing more was paid`, {
        paymentId: prev.paymentId,
        transactionId: prev.transactionId,
      });
    }
    const record = this.#record(s.offer, paymentId, prev.requestHash, built, s.url, s.method, { attempt, replaces: prev.paymentId, ...(prev.anchor ? { anchor: prev.anchor } : {}) });
    await this.#store.save(record);
    return record;
  }

  #record(offer: SelectedOffer, paymentId: string, requestHash: string, built: PayResult, url: string, method: string, extra: Partial<ArtifactRecord>): ArtifactRecord {
    const now = this.#now();
    return {
      paymentId,
      createdAtMs: now,
      updatedAtMs: now,
      status: 'signed',
      url,
      method,
      requestHash,
      transactionId: built.transactionId,
      kind: offer.kind,
      amount: offer.requirements.amount,
      asset: offer.requirements.asset,
      network: offer.requirements.network,
      expiresAtMs: built.expiresAtMs,
      consumed: built.consumed,
      paymentPayload: built.paymentPayload,
      ...(offer.kind === 'intent' && isRecord((built as Partial<IntentPayResult>).intent) ? { intent: (built as IntentPayResult).intent } : {}),
      ...extra,
    };
  }

  /**
   * Whether a built payment may be paid. The KAS it takes is held to the payer's KAS ceiling.
   * Without an explicit ceiling for its merchant asset or for KAS, `approve` must say yes to its
   * cost. It is asked for every attempt, a rebuilt one included.
   */
  async #authorized(
    offer: SelectedOffer,
    reasons: PaymentApproval['reasons'],
    built: PayResult,
    caps: PayerCapabilities,
    url: string,
    method: string,
    attempt: number,
    replaces?: string,
  ): Promise<boolean> {
    // The KAS the payment takes (amount, carrier, fee, and the whole cost of a KAS-paid swap) is
    // held to the payer's KAS ceiling.
    const cost = paymentCost(offer, built);
    const kasCap = this.#kasCeiling(caps);
    if (kasCap !== undefined && BigInt(cost.kasSpent) > BigInt(kasCap)) return false;
    if (kasCap === undefined && BigInt(cost.kasSpent) > 0n && !reasons.includes('no_spend_cap')) reasons.push('no_kas_cap');
    if (reasons.length === 0) return true;
    if (!this.#o.approve) return false;
    const req: PaymentApproval = { offer, url, method, reasons, cost, attempt };
    if (replaces !== undefined) req.replaces = replaces;
    return (await this.#o.approve(req)) === true;
  }

  /** Runs `f` after every earlier call holding `key` finished. */
  async #exclusive<T>(key: string, f: () => Promise<T>): Promise<T> {
    const prev = this.#locks.get(key) ?? Promise.resolve();
    let release!: () => void;
    const mine = new Promise<void>((r) => (release = r));
    const tail = prev.then(() => mine);
    this.#locks.set(key, tail);
    await prev;
    try {
      return await f();
    } finally {
      release();
      if (this.#locks.get(key) === tail) this.#locks.delete(key);
    }
  }

  /**
   * An invoice's pay endpoint as the retry's transport. These outcomes leave the payment `pending`
   * and it is re-sent per `classifyStatus` and `classifyFailure`:
   * - No answer.
   * - An HTTP error without a settlement.
   * - A settlement that is still pending.
   *
   * A refusal is `rejected`, and a success must verify against the stored artifact.
   */
  #invoiceSend(invoices: InvoiceClient, id: string): SendOnce {
    return async (record) => {
      const { paymentId, transactionId } = record;
      let settlement: SettlementResponse;
      try {
        settlement = await invoices.pay(id, record.paymentPayload);
      } catch (e) {
        const err = e instanceof KobX402Error ? e : undefined;
        const status = err?.status ?? 0;
        await this.#mark(paymentId, { status: 'pending', note: `the invoice payment got no settlement (${status ? `HTTP ${status}` : 'no answer'}); the facilitator may hold it` });
        const error = pendingError(paymentId, transactionId, `the invoice payment got no settlement: ${(e as Error)?.message ?? String(e)}`, e, status || undefined);
        if (err?.diagnostic) error.diagnostic = err.diagnostic;
        error.retryable = err?.retryable === true;
        return { ok: false, error, step: classifyStatus(status, err?.diagnostic, err?.retryable === true), outcome: err?.diagnostic ?? (status ? `http_${status}` : 'unknown') };
      }
      if (settlement.success !== true) {
        const k = isRecord(settlement.extensions?.kaspa) ? (settlement.extensions.kaspa as Record<string, unknown>) : {};
        const diagnostic = typeof k.diagnostic === 'string' ? k.diagnostic : undefined;
        const retryable = k.retryable === true;
        const message = typeof k.message === 'string' ? k.message : (settlement.errorReason ?? '');
        const step = classifyFailure(diagnostic, retryable);
        // Still being settled at the facilitator, such as an intent executing or the node
        // unreachable. It is not a failure of this payment.
        const pending = step === 'resend';
        const failure: NonNullable<ArtifactRecord['failure']> = { retryable, message };
        if (diagnostic !== undefined) failure.diagnostic = diagnostic;
        if (k.details !== undefined) failure.details = k.details;
        await this.#mark(paymentId, { status: pending ? 'pending' : 'rejected', failure });
        const init: ConstructorParameters<typeof KobX402Error>[2] = { retryable, paymentId, transactionId };
        if (diagnostic !== undefined) init.diagnostic = diagnostic;
        if (settlement.errorReason !== undefined) init.reason = settlement.errorReason;
        if (k.details !== undefined) init.details = k.details;
        const error = new KobX402Error(pending ? 'payment_pending' : 'payment_failed', `invoice payment ${pending ? 'not settled yet' : 'rejected'}: ${diagnostic ?? 'unknown'}: ${message}`, init);
        return { ok: false, error, step, outcome: diagnostic ?? 'rejected' };
      }
      try {
        verifyRecordSettlement(settlement, record);
      } catch (e) {
        await this.#mark(paymentId, { status: 'pending', note: 'the invoice settlement did not verify' });
        const error = new KobX402Error('invalid_settlement', `invoice settlement rejected: ${(e as Error).message}`, { cause: e, paymentId, transactionId });
        return { ok: false, error, step: 'stop', outcome: 'invalid_settlement' };
      }
      await this.#mark(paymentId, { status: 'settled' });
      return { ok: true, receipt: receiptOf(record, settlement) };
    };
  }

  /** The paid HTTP request as the retry's transport. */
  #httpSend(baseInit: RequestInit): SendOnce {
    return (record) => this.#discloseOnce(record, baseInit);
  }

  /**
   * One send of a stored artifact. The outcome is classified for the retry as one of:
   * - `resend`, when it is unknown (no answer, a 5xx, a 2xx without a settlement,
   *   `settlement_pending`).
   * - `rebuild`, when the facilitator failed it and released its inputs.
   * - `stop`.
   */
  async #discloseOnce(record: ArtifactRecord, baseInit: RequestInit): Promise<SendResult> {
    const { paymentId, transactionId, url: expectedHref } = record;
    const headers = new Headers(baseInit.headers);
    headers.set(HEADER_PAYMENT_SIGNATURE, encodePaymentSignature(record.paymentPayload));
    const retryInit: RequestInit = { ...baseInit, headers };

    let second: Response;
    try {
      second = await this.#send(expectedHref, retryInit, 'paid retry', true);
    } catch (e) {
      if (e instanceof KobX402Error && e.code === 'redirect') {
        // Never send again to a merchant that redirects a paid request.
        await this.#mark(paymentId, { status: 'pending', note: 'the paid retry was redirected; the merchant may hold the payment' });
        return { ok: false, error: pendingError(paymentId, transactionId, 'the paid request was redirected; the payment may have been received', e), step: 'stop', outcome: 'redirect' };
      }
      await this.#mark(paymentId, { status: 'pending', note: 'the paid retry failed before a response; the merchant may hold the payment' });
      return { ok: false, error: pendingError(paymentId, transactionId, 'the paid request failed; the payment may have been received', e), step: 'resend', outcome: 'unknown' };
    }

    if (second.status === 402) {
      const failure = await this.#readFailure(second);
      await this.#mark(paymentId, { status: 'rejected', failure });
      const error = new KobX402Error('payment_failed', `payment rejected: ${failure.diagnostic ?? 'unknown'}: ${failure.message ?? ''}`, {
        diagnostic: failure.diagnostic,
        retryable: failure.retryable === true,
        details: failure.details,
        paymentId,
        transactionId,
        status: 402,
      });
      return { ok: false, error, step: classifyFailure(failure.diagnostic, failure.retryable === true), outcome: failure.diagnostic ?? 'rejected' };
    }

    const header = second.headers.get(HEADER_PAYMENT_RESPONSE);
    if (second.status < 200 || second.status >= 300 || !header) {
      await this.#mark(paymentId, { status: 'pending', note: `paid retry answered ${second.status} without a settlement` });
      const k = await this.#readKaspa(second);
      const error = pendingError(paymentId, transactionId, `paid retry answered ${second.status} without a valid PAYMENT-RESPONSE${k.diagnostic ? ` (${k.diagnostic})` : ''}`, undefined, second.status);
      if (k.diagnostic) error.diagnostic = k.diagnostic;
      error.retryable = k.retryable === true;
      return { ok: false, error, step: classifyStatus(second.status, k.diagnostic, k.retryable === true), outcome: k.diagnostic ?? `http_${second.status}` };
    }
    let settlement: SettlementResponse;
    try {
      settlement = decodePaymentResponse(header);
      verifyRecordSettlement(settlement, record);
    } catch (e) {
      await this.#mark(paymentId, { status: 'pending', note: 'PAYMENT-RESPONSE did not verify' });
      const error = new KobX402Error('invalid_settlement', `PAYMENT-RESPONSE rejected: ${(e as Error).message}`, {
        cause: e,
        paymentId,
        transactionId,
        status: second.status,
      });
      return { ok: false, error, step: 'stop', outcome: 'invalid_settlement' };
    }
    await this.#mark(paymentId, { status: 'settled' });
    return { ok: true, receipt: receiptOf(record, settlement), response: second };
  }

  /**
   * `extensions.kaspa` of a JSON error body (409 or 5xx of a paywall), bounded. Empty when there is
   * none.
   */
  async #readKaspa(res: Response): Promise<{ diagnostic?: string; retryable?: boolean }> {
    try {
      const k = (JSON.parse(await readText(res, this.#deadlines.get(res))) as { extensions?: { kaspa?: { diagnostic?: unknown; retryable?: unknown } } })?.extensions?.kaspa;
      const out: { diagnostic?: string; retryable?: boolean } = {};
      if (typeof k?.diagnostic === 'string') out.diagnostic = k.diagnostic;
      if (typeof k?.retryable === 'boolean') out.retryable = k.retryable;
      return out;
    } catch {
      return {};
    }
  }

  /**
   * Invalidates a signed payment by spending one of its P2PK inputs back to the payer. It is
   * meaningful only while the payment is not accepted, because a transaction that is already
   * accepted cannot be revoked. Wallet mode revokes kcc20 and swap-and-pay payments, where the
   * wallet signs the self-spend. The revoke of a native payment needs `privateKeys`.
   */
  async revoke(paymentId: string): Promise<{ transactionId: string; transaction: string; submitted: boolean; spent?: { txid: string; index: number } }> {
    const rec = await this.#store.load(paymentId);
    if (!rec) throw new KobX402Error('revoke_failed', `no artifact ${paymentId}`, { paymentId });
    if (rec.status === 'settled' || rec.status === 'revoked' || rec.status === 'superseded') {
      throw new KobX402Error('revoke_failed', `the payment is ${rec.status}`, { paymentId });
    }
    let r: ReturnType<KobWasm['revoke']>;
    try {
      const feeRate = await resolveFeeRate(this.#o.feeRate);
      if (this.#o.privateKeys?.length) {
        const req: Parameters<KobWasm['revoke']>[0] = { paymentPayload: rec.paymentPayload, privateKeys: this.#o.privateKeys };
        if (this.#o.tokens) req.tokens = this.#o.tokens;
        r = await withFeeFloorAsync(feeRate, this.#o.feeRateFloor, async (rate) => {
          if (rate === undefined) delete req.feeRate;
          else req.feeRate = rate;
          return this.#o.wasm.revoke(req);
        });
      } else {
        // Wallet mode (kcc20 and swap-and-pay payments). The wallet signs the self-spend of one
        // input.
        const wallet = this.#o.wallet as WalletSigner;
        const w = this.#o.wasm;
        if (!w.prepareRevoke || !w.finishRevoke) throw new KobX402Error('revoke_failed', 'this KobWasm has no wallet revoke (prepareRevoke / finishRevoke)', { paymentId });
        const req: Parameters<NonNullable<KobWasm['prepareRevoke']>>[0] = { paymentPayload: rec.paymentPayload, payerPublicKey: wallet.publicKey };
        if (this.#o.tokens) req.tokens = this.#o.tokens;
        const prepared = await withFeeFloorAsync(feeRate, this.#o.feeRateFloor, async (rate) => {
          if (rate === undefined) delete req.feeRate;
          else req.feeRate = rate;
          return w.prepareRevoke!(req);
        });
        r = w.finishRevoke(prepared, await wallet.signInputs(prepared.built.sign));
      }
    } catch (e) {
      if (e instanceof KobX402Error) throw e;
      throw new KobX402Error('revoke_failed', `cannot build the revoke transaction: ${(e as Error).message}`, { cause: e, paymentId });
    }
    if (!this.#o.submit) return { transactionId: r.transactionId, transaction: r.transaction, submitted: false, spent: r.spent };
    let id: string;
    try {
      id = await this.#o.submit(r.transaction);
    } catch (e) {
      throw new KobX402Error('revoke_failed', `the revoke transaction was not accepted: ${(e as Error).message}`, { cause: e, paymentId });
    }
    // The node's answer is a claim. The id of the revoke transaction is the one the client computed
    // from the transaction it signed.
    if (typeof id !== 'string' || lc(id) !== lc(r.transactionId)) {
      throw new KobX402Error('revoke_failed', `the node answered another transaction id than the revoke transaction's (${String(id)}, expected ${r.transactionId}): the artifact stays live`, { paymentId });
    }
    await this.#mark(paymentId, { status: 'revoked', revokeTransactionId: r.transactionId });
    return { transactionId: r.transactionId, transaction: r.transaction, submitted: true, spent: r.spent };
  }

  // Internals.

  /** The funding source this client is configured with. */
  #fundingSource(): FundingSource {
    return this.#o.privateKeys?.length ? 'local-keys' : 'wallet';
  }

  /**
   * A complete funding policy: the funding source, origins, recipients and kinds are all pinned.
   */
  #policyComplete(): boolean {
    const p = this.#o.policy;
    return !!p && p.fundingSource === this.#fundingSource() && !!p.allowedOrigins?.length && !!p.allowedPayTo?.length && !!p.allowedKinds?.length;
  }

  /**
   * Refuses a request to an origin that `policy.allowedOrigins` does not list. Nothing has been
   * sent yet.
   */
  #assertOrigin(href: string, what: string): void {
    if (!this.#origins) return;
    const origin = new URL(href).origin;
    if (!this.#origins.has(origin)) throw new KobX402Error('policy_violation', `${what} is on the origin ${origin}, which the funding policy does not allow`);
  }

  /**
   * The most KAS one payment may take from the payer, with amount, carrier and fee together. It is
   * `maxPay.KAS` (or `maxPayAmount`) when set, else `capabilities.maxAmount.KAS`.
   */
  #kasCeiling(caps: PayerCapabilities): string | undefined {
    const m = caps.maxAmount?.KAS;
    return this.#payBound('KAS') ?? (m === undefined ? undefined : m.toString());
  }

  /**
   * The payer's bound on one payment's spend of `asset`, a swap's pay asset, in that asset's own
   * units.
   */
  #payBound(asset: string): string | undefined {
    return this.#o.maxPay?.[asset] ?? (asset === 'KAS' ? this.#o.maxPayAmount : undefined);
  }

  /**
   * The ranked offers that may be paid, best first, with what keeps each from being paid without
   * asking.
   * - A swap or an intent needs a `maxPay` bound for the pay asset it spends, the first of its
   *   payable assets that has one. It is left out without one, because `approve` cannot stand in
   *   for the bound the builder enforces.
   * - An intent also needs `intentTerms`.
   * - An offer whose merchant asset has no `capabilities.maxAmount` ceiling needs `approve`
   *   (`no_spend_cap`). So does every offer while the funding `policy` is not complete
   *   (`incomplete_policy`).
   * - An offer to a recipient or of a kind the policy does not list is left out.
   */
  #candidates(ranked: SelectedOffer[], caps: PayerCapabilities): { offer: SelectedOffer; reasons: PaymentApproval['reasons'] }[] {
    const out: { offer: SelectedOffer; reasons: PaymentApproval['reasons'] }[] = [];
    const policy = this.#o.policy;
    const complete = this.#policyComplete();
    for (const candidate of ranked) {
      let offer = candidate;
      // The pinned recipients and kinds hold whatever `approve` would say.
      if (policy?.allowedPayTo && !policy.allowedPayTo.includes(offer.requirements.payTo)) continue;
      if (policy?.allowedKinds && !policy.allowedKinds.includes(offer.kind)) continue;
      // An intent is paid only on the payer's own terms (`intentTerms`).
      if (offer.kind === 'intent' && !this.#o.intentTerms) continue;
      if (offer.kind === 'swap' || offer.kind === 'intent') {
        const bounded = payableAssets(offer, caps).find((a) => this.#payBound(a) !== undefined);
        if (bounded === undefined) continue;
        offer = { ...offer, payAsset: bounded };
      }
      const reasons: PaymentApproval['reasons'] = [];
      if (caps.maxAmount?.[offer.asset] === undefined) reasons.push('no_spend_cap');
      if (!complete) reasons.push('incomplete_policy');
      out.push({ offer, reasons });
    }
    return out;
  }

  /**
   * Refuses a second independent payment for the same resource while an earlier artifact is live.
   */
  async #guardResign(url: string, method: string): Promise<void> {
    const now = this.#now();
    const open = (await this.#store.list()).filter((r) => r.url === url && r.method === method && (r.status === 'signed' || r.status === 'pending' || r.status === 'rejected'));
    // Expiry bounds when a facilitator settles the payment, not the transaction
    // (x402-kcc20-profile.md 9.4). A merchant that holds an expired artifact can still broadcast it
    // while its inputs are unspent, so it stays live until one of them is spent.
    const live: ArtifactRecord[] = [];
    for (const r of open) if (r.expiresAtMs > now || (await this.#inputsUnspent(r))) live.push(r);
    if (live.length === 0) return;
    const ids = live.map((r) => r.paymentId);
    const allowed = this.#o.allowResign ? (await this.#o.allowResign(live)) === true : false;
    if (!allowed) {
      throw new KobX402Error(
        'payment_in_flight',
        `an earlier signed payment for this resource is still live (${ids.join(', ')}): the merchant may hold it. Reconcile or revoke() it, or opt in with allowResign`,
        { paymentId: ids[0] as string, transactionId: (live[0] as ArtifactRecord).transactionId },
      );
    }
    // Attempts of one payment share its anchor input. The revoke of one that spends an input of
    // another invalidates that one as well, and a second revoke of the same input could never be
    // submitted.
    const revoked = new Map<string, string>();
    for (const r of live) {
      const by = r.consumed.map(outpointKey).find((k) => revoked.has(k));
      if (by !== undefined) {
        await this.#mark(r.paymentId, { status: 'revoked', revokeTransactionId: revoked.get(by) as string, note: `input ${by} spent by the revoke of another attempt` });
        continue;
      }
      let rv: Awaited<ReturnType<KobX402Client['revoke']>>;
      try {
        rv = await this.revoke(r.paymentId);
      } catch (e) {
        throw new KobX402Error('payment_in_flight', `the earlier payment ${r.paymentId} could not be revoked: ${(e as Error).message}`, { cause: e, paymentId: r.paymentId });
      }
      if (!rv.submitted) throw new KobX402Error('payment_in_flight', `the revoke of ${r.paymentId} was built but not submitted (configure submit)`, { paymentId: r.paymentId });
      if (rv.spent) revoked.set(outpointKey(rv.spent), rv.transactionId);
    }
  }

  /**
   * Whether the payer's inputs of a stored artifact are all still unspent outputs of the payer,
   * judged by its chain context now. The inputs checked are its anchor, else every input that is
   * not an order of its route. One that is gone, accepted or spent by anything else, means the
   * transaction can never be accepted again. A context that cannot be loaded counts as unspent.
   */
  async #inputsUnspent(r: ArtifactRecord): Promise<boolean> {
    const route = r.paymentPayload?.payload?.route;
    const q: ChainContextQuery = { payerAddress: this.#o.payerAddress, network: this.#o.network, kind: r.kind, asset: r.asset, amount: r.amount };
    if (route?.payAsset) q.payAsset = route.payAsset;
    let ctx: ChainContext;
    try {
      ctx = await this.#o.context.load(q);
    } catch {
      return true;
    }
    const owned = new Set([...ctx.utxos.map(outpointKey), ...collectOutpoints(ctx.tokenUtxos).map(outpointKey)]);
    const orders = new Set((route?.orders ?? []).map(outpointKey));
    const mine = r.anchor !== undefined ? [r.anchor] : r.consumed.map(outpointKey).filter((k) => !orders.has(k));
    return mine.length > 0 && mine.every((k) => owned.has(k));
  }

  async #send(expectedHref: string, init: RequestInit, stage: string, paid: boolean): Promise<Response> {
    const deadline = this.#deadline(init);
    let res: Response;
    try {
      res = deadline ? await deadline.race(this.#fetch(expectedHref, { ...init, signal: deadline.signal })) : await this.#fetch(expectedHref, init);
    } catch (e) {
      const msg = `${(e as Error).message} ${((e as Error).cause as Error | undefined)?.message ?? ''}`;
      if (/redirect/i.test(msg)) throw new KobX402Error('redirect', `${stage} was redirected; redirects are rejected`, { cause: e });
      if (paid) throw e;
      throw new KobX402Error('payment_failed', `${stage} failed: ${(e as Error).message}`, { cause: e });
    }
    if (deadline) this.#deadlines.set(res, deadline);
    assertTarget(res, expectedHref, stage);
    return res;
  }

  /**
   * A merchant that never answers, or never finishes its body, cannot stall the payer forever.
   * There is none when the timeout is disabled.
   */
  #deadline(init: RequestInit): Deadline | undefined {
    const ms = this.#o.requestTimeoutMs ?? 30_000;
    return ms > 0 ? startDeadline(ms, init.signal) : undefined;
  }

  async #readPaymentRequired(res: Response): Promise<PaymentRequired> {
    const header = res.headers.get(HEADER_PAYMENT_REQUIRED);
    if (header) return parsePaymentRequired(header);
    return parsePaymentRequired(await readText(res, this.#deadlines.get(res)));
  }

  async #readFailure(res: Response): Promise<KaspaFailure & { reason?: string }> {
    let pr: PaymentRequired | undefined;
    try {
      const header = res.headers.get(HEADER_PAYMENT_REQUIRED);
      pr = parsePaymentRequired(header ?? (await readText(res, this.#deadlines.get(res))));
    } catch {
      return { diagnostic: 'unparsable_corrective_402', retryable: false, message: 'the corrective 402 could not be parsed' };
    }
    const k = pr.extensions?.kaspa;
    const out: KaspaFailure & { reason?: string } = {
      diagnostic: typeof k?.diagnostic === 'string' ? k.diagnostic : pr.error ?? 'unknown',
      retryable: k?.retryable === true,
      message: typeof k?.message === 'string' ? k.message : pr.error ?? '',
    };
    if (k?.details !== undefined) out.details = k.details;
    if (pr.error) out.reason = pr.error;
    return out;
  }

  async #mark(paymentId: string, patch: Partial<Omit<ArtifactRecord, 'paymentId'>>): Promise<void> {
    try {
      await this.#store.update(paymentId, patch);
    } catch {
      // The outcome is already decided. A failed bookkeeping write must not hide it from the
      // caller.
    }
  }

  /**
   * Builds, signs and preflights a payment from a fresh chain context, with a fresh quote for a
   * swap. With `anchor`, which a retry passes, these rules apply:
   * - The anchor must still be one of the payer's unspent outputs. Otherwise an earlier attempt
   *   may have been accepted, and nothing is built.
   * - The payment must spend the anchor. When the coin choice of the builder leaves it out, the
   *   build is repeated once with the payer's outputs that outrank it set aside.
   * - A payment that still does not spend it is refused and never sent.
   */
  async #buildPayment(a: BuildArgs): Promise<{ built: PayResult; payerOwned: Set<string> }> {
    const o = this.#o;
    const { offer, anchor, paymentId } = a;
    const q: ChainContextQuery = { payerAddress: o.payerAddress, network: o.network, kind: offer.kind, asset: offer.asset, amount: offer.requirements.amount };
    if (offer.payAsset) q.payAsset = offer.payAsset;
    const ctx = await o.context.load(q);
    const payerOwned = new Set([...ctx.utxos.map(outpointKey), ...collectOutpoints(ctx.tokenUtxos).map(outpointKey)]);
    if (anchor === undefined) return { built: await this.#buildFrom(ctx, a), payerOwned };
    if (!payerOwned.has(anchor)) {
      throw new KobX402Error(
        'payment_pending',
        `the payment's anchor input ${anchor} is no longer an unspent output of the payer: an earlier attempt may have been accepted, so the payment is not rebuilt (resume or reconcile the earlier attempt)`,
        { diagnostic: 'retry_anchor_spent' },
      );
    }
    const spends = (b: PayResult): boolean => b.consumed.some((c) => outpointKey(c) === anchor);
    let built = await this.#buildFrom(ctx, a);
    if (spends(built)) return { built, payerOwned };
    const narrowed = narrowToAnchor(ctx, anchor);
    if (narrowed) {
      try {
        built = await this.#buildFrom(narrowed, a);
      } catch (e) {
        throw new KobX402Error('payment_failed', `the retry cannot be built around the payment's anchor input ${anchor}: ${(e as Error).message}`, {
          cause: e,
          diagnostic: 'retry_unanchored',
          retryable: true,
          paymentId,
        });
      }
      if (spends(built)) return { built, payerOwned };
    }
    throw new KobX402Error('payment_failed', `the rebuilt payment does not spend the payment's anchor input ${anchor}; it was not sent`, {
      diagnostic: 'retry_unanchored',
      retryable: true,
      paymentId,
    });
  }

  async #buildFrom(ctx: ChainContext, a: BuildArgs): Promise<PayResult> {
    const o = this.#o;
    const { offer, requestHash, paymentId, extensions } = a;
    if (ctx.utxos.length === 0 && !ctx.tokenUtxos?.length) throw new KobX402Error('no_funds', 'the payer has no spendable outputs');
    const routed = offer.kind === 'swap' || offer.kind === 'intent';
    const needsTokens = offer.kind === 'kcc20' || (routed && offer.payAsset !== 'KAS');
    if (needsTokens && !ctx.tokenUtxos?.length) throw new KobX402Error('no_funds', 'the payer has no token UTXOs of the asset this offer is paid with');
    if (offer.kind === 'swap' && !ctx.quote) throw new KobX402Error('no_funds', 'no swap quote: the chain context has no orders to fill');
    const nowMs = this.#now();
    const req: PayRequest = {
      requirements: offer.requirements,
      requestHash,
      payerAddress: o.payerAddress,
      utxos: ctx.utxos,
      paymentId,
      nowMs,
    };
    if (o.privateKeys?.length) req.privateKeys = o.privateKeys;
    if (ctx.tokenUtxos) req.tokenUtxos = ctx.tokenUtxos;
    if (ctx.quote && offer.kind !== 'intent') req.quote = ctx.quote;
    if (offer.payAsset) req.payAsset = offer.payAsset;
    if (o.tokens) req.tokens = o.tokens;
    if (o.capabilities?.allowIssuerControlled) req.allowIssuerControlled = true;
    if (o.maxFeeSompi) req.maxFeeSompi = o.maxFeeSompi;
    const feeRate = await resolveFeeRate(o.feeRate);
    if (!routed) {
      const ttl = o.authorizationTtlSeconds ?? DEFAULT_AUTH_TTL_SECONDS;
      if (!Number.isInteger(ttl) || ttl <= 0) throw new KobX402Error('bad_request', 'authorizationTtlSeconds must be a positive integer');
      req.ttlSeconds = Math.min(ttl, offer.requirements.maxTimeoutSeconds);
    }
    // A swap and an intent are never built without the payer's bound for the asset they pay with.
    const bound = routed && offer.payAsset ? this.#payBound(offer.payAsset) : undefined;
    if (routed && bound === undefined) throw new KobX402Error('spend_not_authorized', `no maxPay bound for the pay asset ${offer.payAsset ?? '?'}: nothing is built`, { paymentId });
    if (bound !== undefined) req.maxPayAmount = bound;
    if (offer.kind === 'native') {
      // The builder requires the payer's own cap. That is the configured KAS ceiling, else exactly
      // the offered amount, which `approve` is then asked about. An offer above the ceiling was
      // never selected.
      const cap = o.capabilities?.maxAmount?.KAS;
      req.maxAmountSompi = cap === undefined ? offer.requirements.amount : cap.toString();
    }
    if (o.maxCarrierSompi) req.maxCarrierSompi = o.maxCarrierSompi;

    let result: PayResult;
    try {
      result = await withFeeFloorAsync(feeRate, o.feeRateFloor, (rate) => {
        if (rate === undefined) delete req.feeRate;
        else req.feeRate = rate;
        return offer.kind === 'intent' ? this.#signIntent(req, a) : this.#sign(offer, req);
      });
    } catch (e) {
      if (e instanceof KobX402Error) throw e;
      const info = e as { diagnostic?: string; reason?: string; retryable?: boolean; details?: unknown; message?: string };
      throw new KobX402Error('payment_failed', `cannot build the payment: ${info.message ?? String(e)}`, {
        cause: e,
        paymentId,
        ...(info.diagnostic ? { diagnostic: info.diagnostic } : {}),
        ...(info.reason ? { reason: info.reason } : {}),
        ...(info.retryable !== undefined ? { retryable: info.retryable } : {}),
        ...(info.details !== undefined ? { details: info.details } : {}),
      });
    }
    // The payment identifier is bound by the authorization digest (v2) the builder signed, so it
    // must be the one asked for. No digest covers the rest of the extension (the schema the server
    // advertises) or the resource. They are set here, once, whatever the builder produced.
    if (result.paymentPayload.extensions?.[PAYMENT_IDENTIFIER_KEY]?.info?.id !== paymentId) {
      throw new KobX402Error('payment_failed', 'built payment is inconsistent: the payment identifier it was signed under is not the requested one', { paymentId });
    }
    result.paymentPayload.extensions = extensions;
    if (!result.paymentPayload.resource && a.resource) result.paymentPayload.resource = a.resource;
    this.#checkBuilt(result, offer, requestHash, paymentId, nowMs);
    // An intent's worst case is what its terms let the executor take, with the creation fee
    // included for KAS. It must be within the bound.
    if (offer.kind === 'intent' && bound !== undefined && !(result.payerSpent !== undefined && BigInt(result.payerSpent) <= BigInt(bound))) {
      throw new KobX402Error('preflight_failed', `the intent's worst case (${result.payerSpent ?? '?'} of ${offer.payAsset ?? '?'}) is above the payer's maxPay bound ${bound}: give tighter intentTerms`, {
        diagnostic: 'overpayment',
        paymentId,
      });
    }

    // Everything the transaction spends must be an output the payer's own chain context reported.
    const quoted = offer.kind === 'intent' ? undefined : ctx.quote;
    const known = new Set([...ctx.utxos, ...collectOutpoints(ctx.tokenUtxos), ...collectOutpoints(quoted)].map((u) => (typeof u === 'string' ? u : `${u.txid}:${u.index}`)));
    for (const c of result.consumed) {
      if (!known.has(`${c.txid}:${c.index}`)) throw new KobX402Error('payment_failed', `built payment spends ${c.txid}:${c.index}, which is not in the payer's chain context`, { paymentId });
    }

    const pf: Parameters<KobWasm['preflight']>[0] = { requirements: offer.requirements, paymentPayload: result.paymentPayload, requestHash, nowMs };
    if (ctx.virtualDaaScore) pf.virtualDaaScore = ctx.virtualDaaScore;
    if (o.tokens) pf.tokens = o.tokens;
    if (o.capabilities?.allowIssuerControlled) pf.allowIssuerControlled = true;
    if (bound !== undefined && offer.payAsset) {
      pf.maxPay = bound;
      pf.maxPayAsset = offer.payAsset;
    }
    if (o.maxCarrierSompi) pf.maxCarrierSompi = o.maxCarrierSompi;
    const report = o.wasm.preflight(pf);
    if (!report.ok) {
      throw new KobX402Error('preflight_failed', `the built payment failed preflight: ${report.diagnostic ?? ''} ${report.message ?? ''}`.trim(), {
        diagnostic: report.diagnostic,
        paymentId,
      });
    }
    if (report.transactionId && report.transactionId !== result.transactionId) {
      throw new KobX402Error('preflight_failed', 'preflight recomputed a different transaction id', { paymentId });
    }
    return result;
  }

  /**
   * An intent offer, the creation of a router intent with the payer's `intentTerms`. It uses local
   * keys, or the wallet flow where the wallet signs the inputs of the creation once. The lifetime
   * of the intent, which is its deadline, is the `expiresInMs` of the terms (default 5 min). It is
   * at most the offer's `maxTimeoutSeconds` and, for an invoice, never past its expiry.
   */
  async #signIntent(req: PayRequest, a: BuildArgs): Promise<PayResult> {
    const o = this.#o;
    const terms = a.terms;
    if (!terms) throw new KobX402Error('spend_not_authorized', 'an intent offer is paid only with intentTerms', { paymentId: req.paymentId });
    let lifetime = Math.min(terms.expiresInMs ?? 300_000, req.requirements.maxTimeoutSeconds * 1000);
    if (a.intentLifetimeCapMs !== undefined) lifetime = Math.min(lifetime, a.intentLifetimeCapMs);
    if (!(lifetime > 0)) throw new KobX402Error('invalid_payment_required', 'no time is left to execute an intent', { paymentId: req.paymentId });
    const options: IntentOptions = { ...terms, expiresInMs: lifetime };
    if (req.feeRate !== undefined) options.feeRate = req.feeRate;
    const ireq: IntentPayRequest = {
      requirements: req.requirements,
      requestHash: req.requestHash,
      payAsset: req.payAsset ?? '',
      utxos: req.utxos,
      nowMs: req.nowMs,
      options,
      paymentId: req.paymentId,
    };
    if (req.tokenUtxos) ireq.tokenUtxos = req.tokenUtxos;
    if (req.tokens) ireq.tokens = req.tokens;
    if (req.allowIssuerControlled) ireq.allowIssuerControlled = true;
    const w = o.wasm;
    if (o.privateKeys?.length) {
      if (!w.payIntent) throw new KobX402Error('unsupported', 'this KobWasm has no payIntent (intent mode)');
      return w.payIntent({ ...ireq, privateKeys: o.privateKeys });
    }
    if (!w.prepareIntent || !w.finishIntent) throw new KobX402Error('unsupported', 'this KobWasm has no prepareIntent / finishIntent (intent mode, wallet flow)');
    const wallet = o.wallet as WalletSigner;
    const prepared = w.prepareIntent({ ...ireq, payerPublicKey: wallet.publicKey });
    return w.finishIntent(prepared, await wallet.signInputs(prepared.built.sign));
  }

  /**
   * Local-key builders, or the wallet flow (unsigned, wallet signs, finish) for kcc20 and
   * swap-and-pay.
   */
  async #sign(offer: SelectedOffer, req: PayRequest): Promise<PayResult> {
    const o = this.#o;
    if (o.privateKeys?.length) {
      return offer.kind === 'native' ? o.wasm.payNative(req) : offer.kind === 'kcc20' ? o.wasm.payKcc20(req) : o.wasm.paySwap(req);
    }
    const wallet = o.wallet as WalletSigner;
    if (offer.kind === 'native') {
      throw new KobX402Error('unsupported', 'a native KAS payment signs the request authorization digest with the funding key: it needs a local key (wallets sign transactions, not digests)');
    }
    req.payerPublicKey = wallet.publicKey;
    if (offer.kind === 'kcc20') {
      const unsigned = o.wasm.buildKcc20Unsigned(req);
      return o.wasm.finishKcc20(unsigned, await wallet.signInputs(unsigned.built.sign));
    }
    const prepared = o.wasm.prepareSwap(req);
    return o.wasm.finishSwap(prepared, await wallet.signInputs(prepared.built.sign));
  }

  /**
   * Cheap structural checks on what the wasm returned, independent of the wasm's own verification.
   */
  #checkBuilt(r: PayResult, offer: SelectedOffer, requestHash: string, paymentId: string, nowMs: number): void {
    const p = r.paymentPayload;
    const fail = (m: string): never => {
      throw new KobX402Error('payment_failed', `built payment is inconsistent: ${m}`, { paymentId });
    };
    if (p.x402Version !== X402_VERSION) fail('x402Version');
    if (canonicalJson(p.accepted) !== canonicalJson(offer.requirements)) fail('accepted differs from the selected offer');
    if (lc(p.payload.requestHash) !== requestHash) fail('requestHash differs from the derived fingerprint');
    if (p.payload.transactionEncoding !== offer.requirements.extra.transactionEncoding) fail('transactionEncoding');
    if (!HEX64.test(r.transactionId)) fail('transaction id');
    if (p.extensions?.[PAYMENT_IDENTIFIER_KEY]?.info?.id !== paymentId) fail('payment identifier not echoed');
    if (!(r.expiresAtMs > nowMs)) fail('authorization already expired');
    if (r.consumed.length === 0) fail('no consumed outpoints');
    if (offer.kind === 'intent') {
      if (p.payload.route?.binding !== BINDING_INTENT || p.payload.route.payAsset !== offer.payAsset) fail('not an intent creation for the selected pay asset');
      if (!isRecord((r as Partial<IntentPayResult>).intent)) fail('no intent handle');
    }
  }
}

// Helpers.

/** What a built payment costs the payer, which is what `approve` is shown. */
export function paymentCost(offer: SelectedOffer, built: PayResult): PaymentCost {
  const fee = BigInt(built.feeSompi);
  const carrier = BigInt(offer.requirements.extra.token?.carrier ?? '0');
  let kas: bigint;
  if (offer.kind === 'native') kas = BigInt(offer.requirements.amount) + fee;
  else if (offer.kind === 'kcc20') kas = carrier + fee;
  else if (built.kasSpent !== undefined) kas = BigInt(built.kasSpent);
  else if (offer.payAsset === 'KAS' && built.payerSpent !== undefined) kas = BigInt(built.payerSpent);
  else kas = carrier + fee;
  const cost: PaymentCost = {
    asset: offer.requirements.asset,
    amount: offer.requirements.amount,
    feeSompi: built.feeSompi,
    carrierSompi: carrier.toString(),
    kasSpent: kas.toString(),
  };
  if (offer.kind === 'swap' || offer.kind === 'intent') {
    if (offer.payAsset) cost.payAsset = offer.payAsset;
    if (built.payerSpent !== undefined) cost.payerSpent = built.payerSpent;
  }
  return cost;
}

/**
 * The chain context without the payer's outputs that a largest-first coin choice would take before
 * the anchor. In the anchor's own list (KAS coins, or the token UTXOs of its covenant) these are
 * every other output at least as large. `undefined` when the anchor is in neither list.
 */
function narrowToAnchor(ctx: ChainContext, anchor: string): ChainContext | undefined {
  const kas = ctx.utxos.find((u) => outpointKey(u) === anchor);
  if (kas) {
    const a = BigInt(kas.amount);
    return { ...ctx, utxos: ctx.utxos.filter((u) => u === kas || BigInt(u.amount) < a) };
  }
  const tokens = ctx.tokenUtxos ?? [];
  const keyOf = (t: TokenUtxoJson): string => outpointKey({ txid: String(t.transactionId ?? ''), index: Number(t.index) });
  const tok = tokens.find((t) => keyOf(t) === anchor);
  if (!tok) return undefined;
  const units = (t: TokenUtxoJson): bigint => {
    const st = t.state as { amount?: unknown } | undefined;
    try {
      return BigInt(String(st?.amount ?? t.amount ?? 0));
    } catch {
      return 0n;
    }
  };
  const a = units(tok);
  return { ...ctx, tokenUtxos: tokens.filter((t) => t === tok || t.covenantId !== tok.covenantId || units(t) < a) };
}

/**
 * Every `{ transactionId, index }` outpoint found anywhere in a JSON value, such as UTXO JSON,
 * quotes and order legs.
 */
function collectOutpoints(v: unknown, out: { txid: string; index: number }[] = []): { txid: string; index: number }[] {
  if (Array.isArray(v)) for (const x of v) collectOutpoints(x, out);
  else if (v !== null && typeof v === 'object') {
    const r = v as Record<string, unknown>;
    if (typeof r.transactionId === 'string' && typeof r.index === 'number') out.push({ txid: r.transactionId.toLowerCase(), index: r.index });
    for (const x of Object.values(r)) collectOutpoints(x, out);
  }
  return out;
}

function requestBody(body: RequestInit['body']): string | Uint8Array | null {
  if (body === undefined || body === null) return null;
  if (typeof body === 'string') return body;
  if (body instanceof Uint8Array) return body;
  if (body instanceof ArrayBuffer) return new Uint8Array(body);
  if (body instanceof URLSearchParams) return body.toString();
  throw new KobX402Error('bad_request', 'paid requests support string, Uint8Array, ArrayBuffer and URLSearchParams bodies only');
}

function paymentIdentifierExtensions(pr: PaymentRequired, id: string): NonNullable<PaymentPayload['extensions']> {
  const adv = pr.extensions?.[PAYMENT_IDENTIFIER_KEY] as PaymentIdentifierExtension | undefined;
  const ext: PaymentIdentifierExtension = { info: { ...(adv?.info ?? { required: false }), id } };
  if (adv?.schema) ext.schema = adv.schema;
  return { [PAYMENT_IDENTIFIER_KEY]: ext };
}

/**
 * The normalized `policy.allowedOrigins` of `o`, after checking the policy against the client.
 * `undefined` when none is pinned.
 */
function checkPolicy(o: KobX402ClientOptions): Set<string> | undefined {
  const p = o.policy;
  if (!p) return undefined;
  const source: FundingSource = o.privateKeys?.length ? 'local-keys' : 'wallet';
  if (p.fundingSource !== undefined && p.fundingSource !== source) {
    throw new KobX402Error('bad_request', `the funding policy requires the source ${p.fundingSource}, this client funds from ${source}`);
  }
  for (const k of p.allowedKinds ?? []) {
    if (!['native', 'kcc20', 'swap', 'intent'].includes(k)) throw new KobX402Error('bad_request', `unknown offer kind ${String(k)} in the funding policy`);
  }
  if (!p.allowedOrigins) return undefined;
  const out = new Set<string>();
  for (const origin of p.allowedOrigins) {
    let u: URL;
    try {
      u = new URL(origin);
    } catch (e) {
      throw new KobX402Error('bad_request', `allowed origin ${origin} is not an absolute URL`, { cause: e });
    }
    if (u.username || u.password || u.search || u.hash || u.pathname !== '/' || origin.replace(/\/$/, '') !== u.origin) {
      throw new KobX402Error('bad_request', `allowed origin ${origin} must be an origin only (scheme, host and port)`);
    }
    assertSecureUrl(u, 'an allowed origin', o.allowInsecureHttp === true);
    out.add(u.origin);
  }
  return out;
}

/**
 * The 402 must be about the resource the client requested, so its `resource.url` is the actual
 * request URL.
 */
function assertResource(pr: PaymentRequired, expectedHref: string): void {
  let advertised: string;
  try {
    advertised = normalizeUrl(pr.resource.url);
  } catch (e) {
    throw new KobX402Error('invalid_payment_required', `the 402's resource URL is invalid: ${pr.resource.url}`, { cause: e });
  }
  if (advertised !== expectedHref) {
    throw new KobX402Error('invalid_payment_required', `the 402 advertises the resource ${advertised}, not the requested ${expectedHref}`);
  }
}

function assertTarget(res: Response, expectedHref: string, stage: string): void {
  let effective: string;
  try {
    effective = new URL(res.url).href;
  } catch {
    throw new KobX402Error('redirect', `${stage} did not expose a valid effective response URL`);
  }
  if (res.redirected || (res.status >= 300 && res.status < 400) || effective !== expectedHref) {
    throw new KobX402Error('redirect', `${stage} redirected away from the authorized request URL`);
  }
}

/**
 * Reads at most `MAX_BODY_BYTES`. The body is consumed in chunks and cancelled at the cap, never
 * buffered whole. Each chunk is awaited under the request's deadline when it has one.
 */
async function readText(res: Response, deadline: Deadline | undefined): Promise<string> {
  const tooLarge = (): KobX402Error => new KobX402Error('invalid_payment_required', 'response body too large');
  const declared = Number(res.headers.get('content-length') ?? '0');
  if (declared > MAX_BODY_BYTES) {
    await res.body?.cancel().catch(() => undefined);
    throw tooLarge();
  }
  if (!res.body) return '';
  const reader = res.body.getReader();
  const chunks: Uint8Array[] = [];
  let size = 0;
  for (;;) {
    const { done, value } = deadline ? await deadline.read(reader) : await reader.read();
    if (done) break;
    size += value.byteLength;
    if (size > MAX_BODY_BYTES) {
      await reader.cancel().catch(() => undefined);
      throw tooLarge();
    }
    chunks.push(value);
  }
  return new TextDecoder().decode(Buffer.concat(chunks));
}

function pendingError(paymentId: string, transactionId: string, message: string, cause?: unknown, status?: number): KobX402Error {
  const init: ConstructorParameters<typeof KobX402Error>[2] = { paymentId, transactionId };
  if (cause !== undefined) init.cause = cause;
  if (status !== undefined) init.status = status;
  return new KobX402Error('payment_pending', `${message} (artifact ${paymentId} is stored; reconcile or revoke it)`, init);
}

/**
 * The custody class a plain `kcc20` requirement names in `extra.token.custody`. Its settlement
 * must repeat it in `extensions.kaspa.custody` (x402-kcc20-profile.md 4.3 and section 10). It is
 * null for every other offer (native, swap-and-pay, intent).
 */
export function kcc20Custody(r: PaymentRequirements | undefined): Custody | null {
  const extra = r && isRecord(r.extra) ? r.extra : null;
  if (!extra || extra.profile !== 'kcc20' || extra.route !== undefined || !isRecord(extra.token)) return null;
  const c = extra.token.custody;
  return c === 'unconditional' || c === 'issuer-controlled' ? c : null;
}

/**
 * The id of the transaction a payment request carried, as its settlement reports it. That is
 * `transaction` for a direct payment, and for an intent payment the creation of the intent
 * (`extensions.kob.intent.creation`), whose `transaction` is the execution. It is undefined when
 * the settlement does not name it as a 32-byte hex id.
 */
export function settledRequestTransaction(s: SettlementResponse, intent: boolean): string | undefined {
  const kob = s.extensions?.kob;
  const creation = isRecord(kob) && isRecord(kob.intent) ? kob.intent.creation : undefined;
  const id = intent ? creation : s.transaction;
  return typeof id === 'string' && HEX64.test(lc(id)) ? lc(id) : undefined;
}

/**
 * Checks the PAYMENT-RESPONSE of a paid retry, or the answer of an invoice's pay endpoint. It
 * must show success for exactly the transaction the client signed. A `kcc20` response must also
 * show the custody class of the accepted offer, which is `kcc20Custody` of it. For an intent
 * payment (`intent`), `transaction` is the facilitator's execution, any transaction id, and the
 * creation the client signed is `extensions.kob.intent.creation`.
 */
export function verifySettlement(s: SettlementResponse, amount: string, network: string, transactionId: string, custody: Custody | null = null, intent = false): void {
  if (s === null || typeof s !== 'object' || s.success !== true) throw new KobX402Error('invalid_settlement', 'settlement is not a success');
  if (typeof s.transaction !== 'string' || !HEX64.test(lc(s.transaction))) throw new KobX402Error('invalid_settlement', 'settlement transaction is not a transaction id');
  if (intent) {
    if (settledRequestTransaction(s, true) !== lc(transactionId)) {
      throw new KobX402Error('invalid_settlement', 'the settled intent was not created by the signed transaction (extensions.kob.intent.creation)');
    }
  } else if (lc(s.transaction) !== lc(transactionId)) {
    throw new KobX402Error('invalid_settlement', 'settlement transaction id differs from the signed transaction');
  }
  if (s.amount !== amount) throw new KobX402Error('invalid_settlement', 'settlement amount differs from the accepted amount');
  if (s.network !== network) throw new KobX402Error('invalid_settlement', 'settlement network differs from the accepted network');
  if (custody !== null) {
    const k = isRecord(s.extensions) && isRecord(s.extensions.kaspa) ? s.extensions.kaspa : null;
    if (!k || k.custody !== custody) throw new KobX402Error('invalid_settlement', `settlement custody class differs from the accepted offer's (${custody})`);
  }
}

/**
 * `verifySettlement` against a stored artifact: its amount, network, signed transaction, custody
 * class and intent mode.
 */
export function verifyRecordSettlement(s: SettlementResponse, record: Pick<ArtifactRecord, 'amount' | 'network' | 'transactionId' | 'kind' | 'paymentPayload'>): void {
  const accepted = record.paymentPayload?.accepted;
  const intent = record.kind === 'intent' || accepted?.extra?.route?.binding === BINDING_INTENT;
  verifySettlement(s, record.amount, record.network, record.transactionId, kcc20Custody(accepted), intent);
}

/**
 * The receipt of a stored artifact that settled with `settlement`. The retry fills in the counts.
 */
function receiptOf(record: ArtifactRecord, settlement: SettlementResponse): PaymentReceipt {
  const r: PaymentReceipt = {
    paymentId: record.paymentId,
    transactionId: record.transactionId,
    settledTransaction: lc(settlement.transaction),
    amount: record.amount,
    asset: record.asset,
    network: record.network,
    kind: record.kind,
    settlement,
    attempts: 1,
    resends: 0,
    superseded: [],
  };
  if (record.intent) r.intent = record.intent;
  return r;
}

/** What one payment is built from. */
interface BuildArgs {
  offer: SelectedOffer;
  requestHash: string;
  paymentId: string;
  extensions: NonNullable<PaymentPayload['extensions']>;
  resource?: Resource;
  /** A retry: the outpoint every attempt spends. */
  anchor?: string;
  /** An intent offer: the payer's terms. */
  terms?: IntentPayTerms;
  /** Invoices: the most the intent may live, which is the time left before the invoice expires. */
  intentLifetimeCapMs?: number;
}

/**
 * One send of a stored artifact and how it ended. It is the retry's transport: a paid HTTP request
 * or an invoice's pay endpoint.
 */
type SendResult = { ok: true; receipt: PaymentReceipt; response?: Response } | { ok: false; error: KobX402Error; step: RetryStep; outcome: string };
type SendOnce = (record: ArtifactRecord) => Promise<SendResult>;
