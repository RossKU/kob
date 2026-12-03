// The "Private key" wallet: the app's side of the sandboxed signer frame (signer.html,
// src/signer). The key never enters this page. It is typed into the frame, held in the frame's
// memory and used there after the user approves in the frame. This side only sees the public key
// and the signatures, through the validated messages of signer/protocol.ts. Reloading the page or
// removing the frame forgets the key.
import type { BuiltTx, Hex, InputSignature, TxJson } from '../kob/types';
import type { PrevTxs } from '../kob/prev-tx';
import { normalizeNetwork, pubkeyToAddress, type KaspaSdk } from '../data/kaspa-sdk';
import type { RegistryRow } from '../signer/table';
import { toSigner, parseSignerMessage, type AppToSigner, type GenesisClaim, type LaunchProofs, type RejectReason, type SignerCap, type SignerNote, type TokenHint, type LockHint } from '../signer/protocol';
import { SIGN_TIMEOUT_MS } from './sigs';
import { WalletError, type SignOptions, type SigningSession, type WalletAdapter, type WalletInfo } from './types';
import type { PrevTxSource } from './prev-txs';

/** The wallet label shown for the private-key signer. */
export const LOCAL_KEY_LABEL = 'Private key';

/** What the app does when the signer frame reports something. */
export interface SignerHostEvents {
  /** The frame loaded a key, given as its x-only public key. */
  onConnected?(pubkey: Hex): void;
  /** The frame forgot its key. */
  onForgotten?(): void;
  /**
   * A signing request is waiting for the user in the frame (true) or is settled (false). The frame
   * must be shown meanwhile.
   */
  onRequest?(active: boolean): void;
  /** The frame's content height in CSS px. The frame is sized to it. */
  onHeight?(px: number): void;
}

interface Waiting {
  id: string;
  /** `prep` holds the signatures of the request's preparation, for a creation (`signChain`). */
  resolve(s: InputSignature[], prep?: InputSignature[]): void;
  reject(e: WalletError): void;
  timer: ReturnType<typeof setTimeout>;
  /**
   * What the frame was given for this request, by transaction id: the request and every update of
   * it.
   */
  shown: Map<string, BuiltTx>;
  /**
   * A re-timed request shows the frame only after RETIME_SHOW_MS. The frame signs it at once when
   * nothing got worse, and then there is no prompt to show.
   */
  show?: ReturnType<typeof setTimeout>;
  /**
   * For a creation: the preparation shown and signed with the request. Its signatures must come
   * back too.
   */
  prep?: BuiltTx;
  /**
   * A step of this session. The frame is shown only when it asks, because the session ended or
   * RETIME_SHOW_MS passed.
   */
  session?: string;
}

/** A session plan waiting for the user's approval in the frame. */
interface Opening {
  id: string;
  resolve(s: SigningSession | null): void;
  reject(e: WalletError): void;
  timer: ReturnType<typeof setTimeout>;
}

/**
 * How long a re-timed request waits before the frame is shown. When the frame accepts it, it is
 * signed in milliseconds without a prompt.
 */
const RETIME_SHOW_MS = 2000;

const REJECT_TEXT: Record<RejectReason, [WalletError['code'], string]> = {
  user: ['rejected', 'You rejected the request in the private key signer.'],
  cancelled: ['rejected', 'The signing request was cancelled.'],
  busy: ['other', 'The private key signer is busy with another request.'],
  'no-key': ['other', 'The private key signer holds no key: connect again.'],
  invalid: ['other', 'The private key signer refused this transaction (it is not signable with this key as built).'],
};

/**
 * The app's end of the signer frame. `post` sends to the frame
 * (`frame.contentWindow.postMessage(m, '*')`), whose origin is opaque. `receive` takes what the
 * page's `message` listener got from the frame after the sender check (`fromSigner`), and drops
 * anything that is not protocol.
 */
export class SignerHost {
  private pub: Hex | null = null;
  private waiting: Waiting | null = null;
  private opening: Opening | null = null;
  /** What the frame announced it can do (`hello`). */
  private caps = new Set<SignerCap>();
  /** The session the frame opened and has not closed, as far as this side knows. */
  private live: string | null = null;
  /** Sessions the frame ended before their plan was through. */
  private closedEarly = new Set<string>();
  private seq = 0;
  /** The id of the request the frame signed last, which is what a re-timed request names. */
  private lastSigned: string | null = null;
  /**
   * The transaction the frame signed last: the request, or the update of it that it showed last.
   */
  private lastSignedTx: BuiltTx | null = null;
  /**
   * The registry table the app sends with each request. The frame does not read it: it takes a
   * listed token's ticker and decimals from the table built into its own bundle (signer/table.ts).
   */
  registryTable: RegistryRow[] | undefined;
  /**
   * The launch proofs the app holds for the tokens of a transaction (app/token-hints.ts). The frame
   * verifies each itself and takes a token's declared ticker and decimals only from one that does.
   */
  launchProofs: ((built: BuiltTx) => LaunchProofs | undefined) | undefined;

  constructor(private readonly post: (m: AppToSigner) => void, private readonly events: SignerHostEvents = {}) {}

  /** The public key of the loaded key, or null. */
  pubkey(): Hex | null {
    return this.pub;
  }

  /** Handles one message from the frame. Anything that is not protocol is dropped. */
  receive(data: unknown): void {
    const m = parseSignerMessage(data);
    if (!m) return;
    switch (m.type) {
      case 'hello':
        this.caps = new Set(m.caps);
        return;
      case 'session-opened': {
        const o = this.opening;
        // A session this side no longer waits for, because it timed out, was cancelled or gave way
        // to another request, is closed at once, so it is never usable.
        if (o?.id !== m.id) {
          this.post(toSigner({ type: 'session-close', sid: m.sid }));
          return;
        }
        this.live = m.sid;
        this.settleOpen(() => o.resolve({ sid: m.sid, txs: m.txs, feeMax: BigInt(m.feeMax), expiresInMs: m.expiresInMs }));
        return;
      }
      case 'session-closed':
        if (this.live === m.sid) {
          this.live = null;
          if (m.reason !== 'done') this.closedEarly.add(m.sid);
        }
        // A step of the ended session now asks the user, so the frame is shown at once.
        if (this.waiting?.session === m.sid && this.waiting.show !== undefined) {
          clearTimeout(this.waiting.show);
          this.waiting.show = undefined;
          this.events.onRequest?.(true);
        }
        return;
      case 'connected':
        this.pub = m.pubkey;
        this.events.onConnected?.(m.pubkey);
        return;
      case 'forgotten':
        this.pub = null;
        this.live = null;
        this.settleOpen((o) => o.reject(new WalletError('other', 'The private key signer forgot its key.')));
        this.settle(null, new WalletError('other', 'The private key signer forgot its key.'));
        this.events.onForgotten?.();
        return;
      case 'height':
        this.events.onHeight?.(m.px);
        return;
      case 'signed':
        if (this.waiting?.id === m.id) {
          // The frame names the transaction it signed. It must be one given for this request,
          // otherwise the answer is not for what was asked.
          const tx = m.txid === undefined ? null : (this.waiting.shown.get(m.txid) ?? null);
          if (m.txid !== undefined && !tx) {
            this.settle(null, new WalletError('no-signature', 'The private key signer signed a transaction it was not given.'));
            return;
          }
          // A creation gets the preparation's signatures with the genesis's, and a plain request
          // gets none.
          if (!!this.waiting.prep !== !!m.prepSignatures) {
            this.settle(null, new WalletError('no-signature', 'The private key signer answered with other signatures than requested.'));
            return;
          }
          this.lastSigned = m.id;
          this.lastSignedTx = tx;
          this.settle(m.signatures, null, m.prepSignatures);
        }
        return;
      case 'rejected': {
        const o = this.opening;
        if (o?.id === m.id) {
          // A rejection by the user, or a cancel, ends the run. When the frame refuses it as not a
          // merge plan, or is busy, the run asks once per transaction.
          if (m.reason === 'user' || m.reason === 'cancelled') this.settleOpen(() => o.reject(new WalletError('rejected', REJECT_TEXT[m.reason][1])));
          else this.settleOpen(() => o.resolve(null));
          return;
        }
        if (this.waiting?.id !== m.id) return;
        const [code, text] = REJECT_TEXT[m.reason];
        this.settle(null, new WalletError(code, text));
        return;
      }
      default:
        return;
    }
  }

  private settleOpen(then: (o: Opening) => void): void {
    const o = this.opening;
    if (!o) return;
    this.opening = null;
    clearTimeout(o.timer);
    this.events.onRequest?.(false);
    then(o);
  }

  /** Whether the frame announced `cap`. */
  supports(cap: SignerCap): boolean {
    return this.caps.has(cap);
  }

  /**
   * Shows the merge plan `plan` in the frame for one approval. Resolves with the session the frame
   * opened, or with null when the frame does not hold sessions or refuses this plan. Each
   * transaction is then approved on its own. Rejects with `rejected` when the user rejects it.
   */
  openSession(plan: BuiltTx[], tokens: TokenHint[], timeoutMs = SIGN_TIMEOUT_MS): Promise<SigningSession | null> {
    if (!this.supports('merge-session')) return Promise.resolve(null);
    if (!this.pub) return Promise.reject(new WalletError('other', 'The private key signer holds no key: connect again.'));
    if (this.waiting || this.opening) return Promise.reject(new WalletError('other', 'The private key signer is busy with another request.'));
    const id = `s${Date.now().toString(36)}${(++this.seq).toString(36)}`;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.post(toSigner({ type: 'cancel', id }));
        this.settleOpen((o) => o.reject(new WalletError('timeout', `Private key signer: no answer after ${Math.round(timeoutMs / 1000)}s.`)));
      }, timeoutMs);
      this.opening = { id, resolve, reject, timer };
      this.events.onRequest?.(true);
      this.post(toSigner({ type: 'session-open', id, plan, tokens, ...this.table() }));
    });
  }

  /**
   * Whether the frame ended the session `sid` before its plan was through, by a step off the plan,
   * expiry or a rejection. A session ended when done does not count.
   */
  endedEarly(sid: string): boolean {
    return this.closedEarly.has(sid);
  }

  /** Ends the session `sid` in the frame (the run is over). */
  closeSession(sid: string): void {
    if (this.live !== sid) return;
    this.live = null;
    this.post(toSigner({ type: 'session-close', sid }));
  }

  private settle(sigs: InputSignature[] | null, err: WalletError | null, prep?: InputSignature[]): void {
    const w = this.waiting;
    if (!w) return;
    this.waiting = null;
    clearTimeout(w.timer);
    if (w.show !== undefined) clearTimeout(w.show);
    this.events.onRequest?.(false);
    if (sigs) w.resolve(sigs, prep);
    else w.reject(err!);
  }

  /**
   * Asks the frame to show a token creation on one confirmation, the genesis `built` and the
   * preparation `prep` it spends, and to sign both once the user approves there. Resolves with the
   * signatures of each.
   */
  signChain(prep: BuiltTx, built: BuiltTx, tokens: TokenHint[], timeoutMs = SIGN_TIMEOUT_MS, genesis?: GenesisClaim, prevTxs?: PrevTxs): Promise<{ prep: InputSignature[]; built: InputSignature[] }> {
    if (!this.pub) return Promise.reject(new WalletError('other', 'The private key signer holds no key: connect again.'));
    if (this.waiting || this.opening) return Promise.reject(new WalletError('other', 'The private key signer is busy with another request.'));
    const id = `r${Date.now().toString(36)}${(++this.seq).toString(36)}`;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.post(toSigner({ type: 'cancel', id }));
        this.settle(null, new WalletError('timeout', `Private key signer: no answer after ${Math.round(timeoutMs / 1000)}s.`));
      }, timeoutMs);
      this.waiting = {
        id, timer, prep, shown: new Map([[built.tx.id, built]]), reject,
        resolve: (sigs, prepSigs) => (prepSigs ? resolve({ prep: prepSigs, built: sigs }) : reject(new WalletError('no-signature', 'The private key signer did not sign the preparation.'))),
      };
      this.events.onRequest?.(true);
      this.post(toSigner({ type: 'sign', id, built, tokens, ...this.table(built), prep, ...(genesis ? { genesis } : {}), ...(prevTxs && Object.keys(prevTxs).length ? { prevTxs } : {}) }));
    });
  }

  /**
   * Asks the frame to show `built` and sign it once the user approves there. `retime` marks a
   * request that re-times the one signed last (retime.ts). `prevTxs` are previous transactions of
   * its inputs, which the frame checks the inputs against (signer/input-facts.ts).
   */
  sign(built: BuiltTx, tokens: TokenHint[], timeoutMs = SIGN_TIMEOUT_MS, retime = false, notes: SignerNote[] = [], session?: string, locks?: LockHint[], prevTxs?: PrevTxs): Promise<InputSignature[]> {
    if (!this.pub) return Promise.reject(new WalletError('other', 'The private key signer holds no key: connect again.'));
    if (this.waiting || this.opening) return Promise.reject(new WalletError('other', 'The private key signer is busy with another request.'));
    const id = `r${Date.now().toString(36)}${(++this.seq).toString(36)}`;
    return new Promise<InputSignature[]>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.post(toSigner({ type: 'cancel', id }));
        this.settle(null, new WalletError('timeout', `Private key signer: no answer after ${Math.round(timeoutMs / 1000)}s.`));
      }, timeoutMs);
      // A step of the live session only. Once the frame closed it, a step is an ordinary request.
      const sid = session !== undefined && session === this.live ? session : undefined;
      const retimeOf = !sid && retime && this.lastSigned ? this.lastSigned : undefined;
      this.waiting = { id, resolve, reject, timer, shown: new Map([[built.tx.id, built]]), ...(sid ? { session: sid } : {}) };
      // A re-timed request or a session step is signed without a prompt when the frame's check
      // passes, so the frame is shown only if it is still waiting by then. A session step shows it
      // at once when the frame ends the session.
      if (retimeOf || sid) this.waiting.show = setTimeout(() => this.waiting?.id === id && this.events.onRequest?.(true), RETIME_SHOW_MS);
      else this.events.onRequest?.(true);
      this.post(toSigner({ type: 'sign', id, built, tokens, ...this.table(built), ...(!sid && notes.length > 0 ? { notes } : {}), ...(retimeOf ? { retimeOf } : {}), ...(sid ? { session: sid } : {}), ...(!sid && locks?.length ? { locks } : {}), ...(prevTxs && Object.keys(prevTxs).length ? { prevTxs } : {}) }));
    });
  }

  private table(built?: BuiltTx): { registry?: RegistryRow[]; declarations?: LaunchProofs } {
    const declarations = built ? this.launchProofs?.(built) : undefined;
    return { ...(this.registryTable ? { registry: this.registryTable } : {}), ...(declarations ? { declarations } : {}) };
  }

  /**
   * The transaction the frame signed last. Null when none, or when it was signed before the frame
   * named it.
   */
  signedTx(): BuiltTx | null {
    return this.lastSignedTx;
  }

  /**
   * The waiting request planned again, with the previous transactions of its unsigned inputs. The
   * frame shows it in its place when its own check lets it (signer/core.ts). Nothing happens while
   * none waits, or while a request other than `forId` waits.
   */
  update(built: BuiltTx, tokens: TokenHint[], prevTxs?: PrevTxs, forId?: string): void {
    const w = this.waiting;
    if (!w || (forId !== undefined && w.id !== forId)) return;
    w.shown.set(built.tx.id, built);
    this.post(toSigner({ type: 'update', id: w.id, built, tokens, ...this.table(built), ...(prevTxs && Object.keys(prevTxs).length ? { prevTxs } : {}) }));
  }

  /** The id of the request waiting for the user, or null. */
  waitingId(): string | null {
    return this.waiting?.id ?? null;
  }

  /** The node's DAA score now, for the times the frame says. Display only. */
  clock(daa: bigint): void {
    this.post(toSigner({ type: 'clock', daa: daa.toString() }));
  }

  /**
   * The user closed the frame while a request was open, so it is cancelled. That is a neutral
   * rejection.
   */
  cancel(): void {
    const o = this.opening;
    if (o) {
      this.post(toSigner({ type: 'cancel', id: o.id }));
      this.settleOpen(() => o.reject(new WalletError('rejected', 'The signing request was cancelled.')));
      return;
    }
    const w = this.waiting;
    if (!w) return;
    this.post(toSigner({ type: 'cancel', id: w.id }));
    this.settle(null, new WalletError('rejected', 'The signing request was cancelled.'));
  }

  /**
   * Tells the frame to drop its key. The caller removes the frame too, which forgets it in any
   * case.
   */
  forget(): void {
    this.post(toSigner({ type: 'forget' }));
    this.pub = null;
    this.live = null;
    this.settleOpen((o) => o.reject(new WalletError('other', 'The private key signer was disconnected.')));
    this.settle(null, new WalletError('other', 'The private key signer was disconnected.'));
  }
}

/** What `createLocalKeyAdapter` needs. */
export interface LocalKeyDeps {
  host: () => SignerHost | null;
  sdk: KaspaSdk;
  /**
   * Registry labels of the transaction's tokens, shown by the frame next to the amounts it decodes
   * itself.
   */
  tokenHints?: (built: BuiltTx) => TokenHint[];
  /**
   * The registry table sent with each request. The frame does not read it (signer/table.ts builds
   * its own table into its bundle).
   */
  registryTable?: () => RegistryRow[];
  /** The launch proofs the app holds for the tokens of a transaction. The frame verifies each. */
  launchProofs?: (built: BuiltTx) => LaunchProofs | undefined;
  /**
   * The page's previous transactions (wallet/prev-txs.ts). Before the frame is asked, every input
   * it is not asked to sign gets the transaction that created it from here, and a transaction the
   * frame signed is held here. Without it the frame is given none, and it refuses such an input.
   */
  prevTxs?: PrevTxSource;
}

/** The `WalletAdapter` over the signer frame (id `local-key`). */
export function createLocalKeyAdapter(deps: LocalKeyDeps): WalletAdapter {
  const pub = (): Hex => {
    const p = deps.host()?.pubkey();
    if (!p) throw new WalletError('other', 'No private key is loaded.');
    return p;
  };
  let network = '';
  const info = (): WalletInfo => {
    const pubkey = pub();
    return { id: 'local-key', label: LOCAL_KEY_LABEL, address: pubkeyToAddress(deps.sdk, pubkey, network), pubkey, network, version: '' };
  };
  return {
    id: 'local-key',
    label: LOCAL_KEY_LABEL,
    // The frame signs any input of its key by digest, covenant inputs included. It is the same
    // `push(sig65)` KasWare returns.
    covenantSigning: 'proven',
    // the frame signs what it is shown: no node of its own to look the inputs up on
    inputPolicy: 'offline',
    detect: () => true,
    async connect(wantNetwork: string): Promise<WalletInfo> {
      network = normalizeNetwork(wantNetwork);
      return info();
    },
    async refresh(): Promise<WalletInfo> {
      return info();
    },
    async signChain([prep, built]: [BuiltTx, BuiltTx], opts: SignOptions = {}): Promise<[InputSignature[], InputSignature[]]> {
      const host = deps.host();
      const pubkey = pub();
      if (!host) throw new WalletError('other', 'No private key is loaded.');
      if ([...prep.sign, ...built.sign].some((s) => s.pubkey !== pubkey)) throw new WalletError('other', 'This transaction asks for a signature of another key.');
      host.registryTable = deps.registryTable?.();
      host.launchProofs = deps.launchProofs;
      // The genesis spends the preparation's output 0, which no index holds yet. It is stored only
      // once the user approved.
      deps.prevTxs?.prepare(prep.tx);
      const prevTxs = opts.prevTxs ?? (await deps.prevTxs?.collect(built));
      const sigs = await host.signChain(prep, built, deps.tokenHints?.(built) ?? [], opts.timeoutMs, opts.genesisClaim, prevTxs);
      // One signature per request, in each request's order. Anything else is not an answer to this
      // request.
      for (const [b, got] of [[prep, sigs.prep], [built, sigs.built]] as const) {
        if (got.length !== b.sign.length || got.some((s, i) => s.inputIndex !== b.sign[i]!.inputIndex)) {
          throw new WalletError('no-signature', 'The private key signer answered with other signatures than requested.');
        }
      }
      deps.prevTxs?.remember(prep.tx);
      deps.prevTxs?.remember(built.tx);
      return [sigs.prep, sigs.built];
    },
    accepted: (tx: TxJson) => deps.prevTxs?.accepted(tx),
    canOpenSession: () => deps.host()?.supports('merge-session') === true,
    async openSession(plan: BuiltTx[], opts: { timeoutMs?: number } = {}): Promise<SigningSession | null> {
      const host = deps.host();
      const pubkey = pub();
      if (!host || plan.length === 0) return null;
      if (plan.some((b) => b.sign.some((s) => s.pubkey !== pubkey))) throw new WalletError('other', 'This transaction asks for a signature of another key.');
      host.registryTable = deps.registryTable?.();
      host.launchProofs = deps.launchProofs;
      return host.openSession(plan, deps.tokenHints?.(plan[0]!) ?? [], opts.timeoutMs);
    },
    closeSession: (sid: string) => deps.host()?.closeSession(sid),
    sessionEnded: (sid: string) => deps.host()?.endedEarly(sid) === true,
    async signTx(built: BuiltTx, opts: SignOptions = {}): Promise<InputSignature[]> {
      const host = deps.host();
      const pubkey = pub();
      if (!host) throw new WalletError('other', 'No private key is loaded.');
      if (built.sign.some((s) => s.pubkey !== pubkey)) throw new WalletError('other', 'This transaction asks for a signature of another key.');
      // The clock goes first, so the frame's first view of the request already says its times from
      // it.
      if (opts.clockDaa !== undefined) host.clock(opts.clockDaa);
      host.registryTable = deps.registryTable?.();
      host.launchProofs = deps.launchProofs;
      // Collected before the frame is asked, so that the app says what is missing and the frame
      // never opens for it.
      const prevTxs = opts.prevTxs ?? (await deps.prevTxs?.collect(built));
      // A request refused as busy names no request of its own, so its replacements go nowhere.
      const busy = host.waitingId() !== null;
      const pending = host.sign(built, deps.tokenHints?.(built) ?? [], opts.timeoutMs, opts.retime === true, opts.signerNotes, opts.session, opts.locks, prevTxs);
      const id = busy ? null : host.waitingId();
      // A replacement goes to the frame with its own previous transactions. It goes once they are
      // had, unless a later replacement went first, so the frame shows the newest plan that can be
      // checked. One whose transactions cannot be had is skipped, as the app skips a plan that
      // fails its checks: the frame keeps what it shows, which it checked in full.
      let planned = 0;
      let posted = 0;
      const replace = (b: BuiltTx) => {
        if (id === null) return;
        const n = ++planned;
        const tokens = deps.tokenHints?.(b) ?? [];
        const post = (p?: PrevTxs) => {
          if (n <= posted) return;
          posted = n;
          host.update(b, tokens, p, id);
        };
        if (!deps.prevTxs) return post();
        deps.prevTxs.collect(b).then(post, () => undefined);
      };
      opts.live?.attach({ replace, clock: (daa) => host.clock(daa) });
      const sigs = await pending;
      // The transaction signed: the request, or the update of it that the frame showed last.
      const signed = host.signedTx() ?? built;
      deps.prevTxs?.remember(signed.tx);
      if (opts.live) opts.live.signed = signed;
      else if (signed !== built) throw new WalletError('no-signature', 'The private key signer signed another transaction than requested.');
      // One signature per request, in the request's order. Anything else is not an answer to this
      // request.
      if (sigs.length !== signed.sign.length || sigs.some((s, i) => s.inputIndex !== signed.sign[i]!.inputIndex)) {
        throw new WalletError('no-signature', 'The private key signer answered with other signatures than requested.');
      }
      return sigs;
    },
  };
}
