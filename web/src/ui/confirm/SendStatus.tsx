// The send flow of an order action as a hook (`useSend`) and its one-line status
// (`SendStatusLine`). The flow runs checking, the final confirmation, waiting for the wallet,
// sending, and submitted (txid, explorer link, then whether the network took it into a block). Or
// it ends with one line saying why nothing was sent.
//
// The final confirmation is the one place the order's details are shown. It is the private-key
// signer's table (signer/summary.ts, decoded from the transaction): the net effect on the wallet,
// what is locked, the fee, then each order with its token and terms. The signer shows it in its
// own frame, and its Approve signs. For an external wallet the app shows the same table, and its
// "Continue in wallet" hands the transaction to the wallet, whose own popup follows.
//
// A user may read the confirmation for a while. An auction whose start passed by the time it is
// signed (`clock-moved`, wallet/sign.ts) is re-timed and signed again. A re-timing
// (`SendJob.retime`) keeps the same terms and moves the times later. The start moves at least as
// much later as the failed signature took. The wallet's last signing time also delays its next
// auction's first start (signing-time.ts). The private-key signer signs the re-timed order without
// asking again when nothing the user confirmed got worse (signer/retime.ts). The app re-times an
// external wallet's auction confirmed later than RETIME_AFTER_MS before it hands it over, and shows
// an updated popup only if something got worse.
//
// While the confirmation is open it follows the market and the clock (`SendJob.replan`, every
// LIVE_MS). Each plan is checked as strictly as the first and put in place of the shown one, so
// what is approved is what is shown. The private-key signer takes it as an update and checks it
// itself (signer/core.ts). The app's popup flashes the changed figures, says so, and holds its
// button for UPDATE_HOLD_MS when one is worse for the user than what was shown. Their times are
// said from the node clock ("in 28 s").
import { createPortal } from 'preact/compat';
import { useEffect, useRef, useState } from 'preact/hooks';
import { useServices, useWallet } from '../../app/context';
import { readClock } from '../../app/env';
import { signerTokenHints } from '../../app/token-hints';
import { explorerTxUrl } from '../../config';
import { t } from '../../i18n';
import type { SigningSummary } from '../../kob/decode';
import type { PlacementRecord } from '../../kob/records';
import { sameOrBetter } from '../../signer/retime';
import { summaryLines, type SignerSummary, type SummaryOrder } from '../../signer/summary';
import { openTokenIdentity, type Row } from './confirm-model';
import { DAA_PER_SECOND, untilWords } from '../../signer/words';
import { expectedOutputs, signAndSubmit, waitForAcceptance } from '../../wallet/sign';
import type { LiveSigning } from '../../wallet/types';
import { Button, CopyText, Modal, RawDetails, Spinner, showToast, unitParts } from '../kit';
import { toasts } from '../kit/toast-store';
import { actedTokens, logoGate } from '../../data/logo-gate';
import { failureToast } from '../notify/failure-toast';
import { classifyFailure } from './confirm-flow';
import { checkBeforeSigning, inputAddressOf, recordAccepted, recordTakeFailure, registryOfJob, type SendJob } from './send';
import { SigningTimer, rememberSigningMs } from './signing-time';
import './send.css';

export type SendPhase = 'checking' | 'confirming' | 'signing' | 'sending' | 'submitted' | 'blocked' | 'rejected' | 'failed';

export interface SendStatus {
  phase: SendPhase;
  /** Blocked, rejected or failed: the one sentence. */
  text?: string;
  /** Failed: the raw wallet or node text, behind "Details". */
  raw?: string | undefined;
  /** Blocked or failed: the finding or failure code. */
  code?: string;
  /** Submitted. */
  txid?: string;
  /** Submitted: whether the network has taken it into a block yet. */
  confirmed?: 'waiting' | 'confirmed' | 'unconfirmed';
  /** Confirming: the table the popup shows, and whether it is the updated one of a re-timing. */
  table?: SignerSummary;
  /**
   * Confirming: the extension commitment of each open-list token of the order and where it came
   * from (`openTokenIdentity`).
   */
  identity?: Row[];
  /** Confirming: the wallet the transaction goes to next (the popup's header). */
  walletLabel?: string;
  updated?: boolean;
  /** Confirming: the job's non-blocking notes (SendJob.notes) when the confirmation opened. */
  notes?: string[];
  /** Confirming: the cells (`cellTexts` keys) the last plan changed, which flash, and its count. */
  changed?: string[];
  rev?: number;
  /** Confirming: the button is held until then, in ms, after a plan worse than the shown one. */
  holdUntil?: number;
  /** Confirming: the node's DAA score now (projected), for the times of the table. */
  daa?: bigint | null;
  /** Confirming: what witnessed the present the plan's times count from (kob/chain-present.ts). */
  witness?: 'agreed' | 'anchored' | 'own-node' | 'unverified' | 'disagree' | null;
  /**
   * Signing: the wallet is not asked yet. A coin of this transaction is an output of the one just
   * sent, which the wallet's node does not see yet.
   */
  waiting?: boolean;
}

export type SendOutcome = { status: 'submitted'; txid: string; records: PlacementRecord[] } | { status: 'stopped'; send: SendStatus };

/** How long the status waits for the transaction to show up in a block. */
const ACCEPTANCE_TIMEOUT_MS = 90_000;
/** How long the line of a transaction the network accepted stays. */
export const ACCEPTED_CLEAR_MS = 60_000;
/**
 * An auction confirmed in the app's popup later than this after the popup opened is planned again
 * with the current clock before the wallet gets it.
 */
export const RETIME_AFTER_MS = 1_000;
/** How often the open final confirmation plans the order again (the market and the clock now). */
export const LIVE_MS = 1_500;
/** How long the app popup's button is held after a plan worse for the user than the shown one. */
export const UPDATE_HOLD_MS = 500;
/** How often the node clock is read again for the open confirmation's times (10 DAA/s between). */
const CLOCK_READ_MS = 5_000;

const sleep = (ms: number) => new Promise<void>((r) => setTimeout(r, ms));

/** The texts of a table by cell. What changes between two plans is told by it. */
export function cellTexts(s: SignerSummary): Map<string, string> {
  const out = new Map<string, string>();
  s.lines.forEach((l, i) => out.set(`l:${i}`, `${l.label}=${l.value}`));
  out.set('fee', s.fee);
  const order = (o: SummaryOrder, key: string) => {
    out.set(`${key}:title`, o.title);
    // A start or an expiry moves with every plan. It is said afresh from the clock and is not
    // counted as a change.
    o.rows.forEach((r, j) => out.set(`${key}:r:${j}`, r.daa ? `${r.label}=@` : `${r.label}=${r.value}`));
    if (o.exit) order(o.exit, `${key}:x`);
  };
  s.orders.forEach((o, i) => order(o, `o:${i}`));
  return out;
}

const changedCells = (a: SignerSummary, b: SignerSummary): string[] => {
  const before = cellTexts(a);
  return [...cellTexts(b)].filter(([k, v]) => before.get(k) !== v).map(([k]) => k);
};

const BUSY: ReadonlySet<SendPhase> = new Set(['checking', 'confirming', 'signing', 'sending']);
export const sendBusy = (s: SendStatus | null): boolean => !!s && BUSY.has(s.phase);

export interface Sender {
  status: SendStatus | null;
  /**
   * Checks, asks the wallet, and sends. It resolves once the node accepted the transaction (its
   * block is awaited in the background) or it stopped.
   */
  send(job: SendJob): Promise<SendOutcome>;
  /** Shows a reason the caller itself stopped for (a plan that cannot be made). */
  stop(text: string, raw?: string, code?: string): void;
  clear(): void;
  /** The user's answer to the final confirmation the app shows (an external wallet). */
  decide(ok: boolean): void;
}

export function useSend(): Sender {
  const services = useServices();
  const wallet = useWallet();
  // The latest wallet session. A ladder sends several transactions from one click.
  const session = useRef(wallet);
  session.current = wallet;
  const [status, setStatus] = useState<SendStatus | null>(null);
  const seq = useRef(0);
  const alive = useRef(true);
  const abort = useRef(new AbortController());
  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
      abort.current.abort();
    };
  }, []);
  // A status belongs to one send. A later one (the next level of a ladder) is never overwritten by
  // an earlier one still waiting for its block.
  const set = (id: number, s: SendStatus | null) => {
    if (alive.current && seq.current === id) setStatus(s);
  };
  // The open popup's answer, and the decoding the user confirmed last. A re-timed order of it needs
  // no second confirmation.
  const answer = useRef<((ok: boolean) => void) | null>(null);
  const confirmedLast = useRef<SigningSummary | null>(null);
  useEffect(() => () => answer.current?.(false), []);
  const identityOf = (j: SendJob, decoded: SigningSummary): Row[] => openTokenIdentity(decoded, registryOfJob(services.registry, j)).rows;
  const tableOf = (j: SendJob, decoded: SigningSummary): SignerSummary =>
    summaryLines(decoded, signerTokenHints(services.kob, j.built, session.current.info?.pubkey ?? null, services.registry, services.config.network), services.kob);

  /**
   * Plans `job` again every LIVE_MS while `running()`. It checks each plan as strictly as the first
   * (`checkBeforeSigning`) and hands each that passes to `onPlan`. A plan that cannot be made or
   * does not pass is skipped, and the shown one stays.
   */
  const follow = (job: SendJob, running: () => boolean, onPlan: (j: SendJob, decoded: SigningSummary) => void): void => {
    if (!job.replan) return;
    const replan = job.replan;
    void (async () => {
      while (running()) {
        await sleep(LIVE_MS);
        if (!running()) return;
        try {
          const next = await replan();
          if (!running() || 'stop' in next) continue;
          const again = await checkBeforeSigning(services, session.current, next);
          if (!running() || 'blocked' in again) continue;
          onPlan(again.job, again.decoded);
        } catch {
          /* the next round tries again */
        }
      }
    })();
  };

  /**
   * The node's DAA score every second while `running()`, for the times of the confirmation. It is
   * read every CLOCK_READ_MS and projected in between.
   */
  const followClock = (running: () => boolean, onDaa: (daa: bigint) => void): void => {
    void (async () => {
      let base: { daa: bigint; at: number } | null = null;
      while (running()) {
        if (!base || Date.now() - base.at >= CLOCK_READ_MS) {
          try {
            base = { daa: (await readClock(services)).daa, at: Date.now() };
          } catch {
            /* projected from the last read */
          }
        }
        if (!running()) return;
        if (base) onDaa(base.daa + (BigInt(Date.now() - base.at) * DAA_PER_SECOND) / 1000n);
        await sleep(1000);
      }
    })();
  };

  /**
   * The final confirmation of an external wallet's job: the popup, and at a late Confirm of an
   * auction its re-timed job. The re-timed job is accepted without asking again when nothing got
   * worse, else shown once more. Returns the job to hand to the wallet, or the status it stopped
   * with.
   */
  const confirmInApp = async (id: number, job: SendJob, decoded: SigningSummary): Promise<SendJob | SendStatus> => {
    let current = job;
    let shown = decoded;
    if (job.retimed && confirmedLast.current && sameOrBetter(confirmedLast.current, shown)) return job;
    let updated = false;
    for (;;) {
      // The popup follows the market and the clock while it is open, so what Continue hands over is
      // what it shows.
      let plannedAt = Date.now();
      let open = true;
      let baseline = shown;
      let view: SendStatus = { phase: 'confirming', table: tableOf(current, shown), identity: identityOf(current, shown), walletLabel: session.current.info?.label ?? '', updated, changed: [], rev: 0, holdUntil: 0, daa: null, witness: job.expected?.present?.witness ?? null, notes: [...(job.notes ?? [])] };
      const draw = () => open && set(id, view);
      follow(current, () => open, (j, d) => {
        const worse = !sameOrBetter(baseline, d);
        if (worse) baseline = d;
        const table = tableOf(j, d);
        const changed = changedCells(view.table!, table);
        current = j;
        shown = d;
        plannedAt = Date.now();
        // The table follows every plan, its times too. Only the figures that changed flash.
        view = {
          ...view, table, identity: identityOf(j, d), changed, rev: (view.rev ?? 0) + (changed.length ? 1 : 0), updated: !!view.updated || worse,
          holdUntil: worse ? Date.now() + UPDATE_HOLD_MS : (view.holdUntil ?? 0),
        };
        draw();
      });
      followClock(() => open, (daa) => {
        view = { ...view, daa };
        draw();
      });
      const ok = await new Promise<boolean>((resolve) => {
        answer.current = resolve;
        draw();
      });
      open = false;
      if (!ok) return { phase: 'rejected', code: 'cancelled', text: t('send.cancelled') };
      set(id, { phase: 'checking' });
      // A popup that follows the market is as fresh as its last plan, and is re-timed only when
      // that is older than two rounds. One that does not follow is re-timed when confirmed later
      // than RETIME_AFTER_MS.
      if (!current.retime || current.submitByDaa == null || Date.now() - plannedAt <= (current.replan ? 2 * LIVE_MS : RETIME_AFTER_MS)) break;
      const next = await current.retime();
      if ('stop' in next) return { phase: 'blocked', ...next.stop };
      const again = await checkBeforeSigning(services, session.current, next).catch(() => null);
      if (!again) return { phase: 'blocked', code: 'check-failed', text: t('send.checkFailed') };
      if ('blocked' in again) return { phase: 'blocked', ...again.blocked };
      const same = sameOrBetter(shown, again.decoded);
      current = again.job;
      shown = again.decoded;
      if (same) break;
      updated = true;
    }
    confirmedLast.current = shown;
    return current;
  };

  const send = async (job: SendJob): Promise<SendOutcome> => {
    const id = ++seq.current;
    const stopped = (s: SendStatus): SendOutcome => {
      set(id, s);
      return { status: 'stopped', send: s };
    };
    set(id, { phase: 'checking' });
    const w = session.current;
    // The node's clock is read alongside the check. The private-key signer is told it before the
    // request, so its first view says "in 90 d" and not a bare DAA score.
    const clock0 = w.adapter?.id === 'local-key' ? readClock(services).then((c) => ({ daa: c.daa, at: Date.now() }), () => null) : null;
    let checked;
    try {
      checked = await checkBeforeSigning(services, w, job);
    } catch (e) {
      return stopped({ phase: 'blocked', code: 'check-failed', text: t('send.checkFailed'), raw: e instanceof Error ? e.message : String(e) });
    }
    if ('blocked' in checked) return stopped({ phase: 'blocked', ...checked.blocked });
    // The job checked is the one signed. The ticket's re-check may have put the plan of the state
    // at the click in its place.
    let final = checked.job;
    // The final confirmation. The private-key signer shows it in its frame. For any other wallet
    // the app shows it first, unless the user confirmed it in the app before (a merge run).
    // A transaction nobody signs (an automatic lock's release) never reaches the wallet, so the app
    // asks for it whatever the wallet.
    if ((w.adapter!.id !== 'local-key' || final.built.sign.length === 0) && !final.preconfirmed) {
      const confirmed = await confirmInApp(id, final, checked.decoded);
      if ('phase' in confirmed) return stopped(confirmed);
      final = confirmed;
    }
    let txid: string;
    for (let attempt = 0; ; attempt++) {
      // The private-key signer follows the market and the clock while the user reads. Its own check
      // decides how each update is shown.
      const jobs = new Map<string, SendJob>([[final.built.tx.id, final]]);
      let reading = true;
      // The signing time of an auction (signing-time.ts): from the hand-over of the transaction
      // signed to the clock check after its signature.
      const timer = new SigningTimer();
      const walletId = w.adapter!.id;
      const live: LiveSigning | null =
        // A session step is not followed while it waits. The frame signs it at once or shows it as
        // a new request.
        walletId === 'local-key' && !final.retimed && !final.session && final.built.sign.length > 0
          ? {
              attach: (to) => {
                follow(final, () => reading, (j) => {
                  jobs.set(j.built.tx.id, j);
                  timer.handed(j.built.tx.id);
                  to.replace(j.built);
                });
                followClock(() => reading, (daa) => to.clock(daa));
              },
            }
          : null;
      const attempt0 = final;
      const signedJob = (): SendJob => (live?.signed ? (jobs.get(live.signed.tx.id) ?? attempt0) : attempt0);
      // How long the auction signed took, kept for this wallet's next first attempt. It is
      // undefined when the order is no auction or was never handed over.
      const signingTime = (): number | undefined => {
        const j = signedJob();
        const ms = j.submitByDaa != null ? timer.since(j.built.tx.id) : null;
        if (ms === null) return undefined;
        rememberSigningMs(walletId, ms);
        return ms;
      };
      try {
        // There is no `inputAddress`. `checkBeforeSigning` has just re-read every covenant or token
        // input on the node (the decoder stops any it does not confirm), and a second read would
        // only add a round trip before the wallet's popup.
        // `addressOf` is for an input spending the change of a transaction this page sent moments
        // ago (a ladder's next level, an order right after another). It waits until the wallet's
        // own node sees it (wallet/visibility.ts).
        const first = clock0 ? await Promise.race([clock0, sleep(LIVE_MS).then(() => null)]) : null;
        const res = await signAndSubmit({
          kob: services.kob, node: services.node, adapter: w.adapter!, built: final.built, network: services.config.network,
          ...(first ? { clockDaa: first.daa + (BigInt(Date.now() - first.at) * DAA_PER_SECOND) / 1000n } : {}),
          ...(final.submitByDaa != null ? { submitByDaa: final.submitByDaa } : {}),
          ...(final.retimed ? { retime: true } : {}),
          ...(final.signerNotes?.length ? { signerNotes: [...final.signerNotes] } : {}),
          ...(final.session ? { session: final.session } : {}),
          ...(final.locks?.length ? { locks: final.locks.map((l) => ({ until: l.until, key: l.key })) } : {}),
          ...(live ? { live: { signing: live, submitByOf: (b) => jobs.get(b.tx.id)?.submitByDaa ?? undefined } } : {}),
          addressOf: inputAddressOf(services),
          onWait: (waiting) => set(id, { phase: 'signing', ...(waiting ? { waiting: true } : {}) }),
          onStage: (s) => {
            if (s === 'signing') timer.handed(attempt0.built.tx.id);
            // The clock check after the signature has just passed.
            if (s === 'submitting') signingTime();
            if (s !== 'signing') reading = false;
            set(id, { phase: s === 'signing' ? 'signing' : 'sending' });
          },
        });
        reading = false;
        final = jobs.get(res.built.tx.id) ?? final;
        txid = res.txid;
        break;
      } catch (e) {
        reading = false;
        // What was signed (an update of the request) is what a re-timing starts from.
        if (live?.signed) final = jobs.get(live.signed.tx.id) ?? final;
        const f = classifyFailure(e);
        if (f.kind === 'rejected') return stopped({ phase: 'rejected', code: f.code, text: f.text });
        // The node already holds exactly this transaction (a double click, or a retry after a lost
        // answer). It is submitted.
        if (f.kind === 'known') {
          txid = final.built.tx.id;
          break;
        }
        // The auction's start passed while it was signed. The same order with later times is
        // checked and signed again, and nothing was sent. The private-key signer signs it without a
        // prompt (signer/retime.ts). Its new start leaves at least the time this signature took
        // (signing-time.ts `retimeLead`), which the wallet's next order starts from too.
        const signingMs = f.code === 'clock-moved' ? signingTime() : undefined;
        if (f.code !== 'clock-moved' || !final.retime || attempt >= CLOCK_RETRIES) {
          // A direct fill the node refused is kept in the wallet's take store as not filled, with
          // why. A refusal before the node (the wallet, the script check) sent nothing.
          if (f.stage === 'submitting') recordTakeFailure(services.kob, w.takes, signedJob().built, w.info?.pubkey ?? null, f.code, f.text);
          return stopped({ phase: 'failed', code: f.code, text: f.text, raw: f.raw });
        }
        set(id, { phase: 'checking' });
        const next = await final.retime(signingMs !== undefined ? { signingMs } : undefined);
        if ('stop' in next) return stopped({ phase: 'blocked', ...next.stop });
        const again = await checkBeforeSigning(services, w, { ...next, retimed: true }).catch(() => null);
        if (!again) return stopped({ phase: 'blocked', code: 'check-failed', text: t('send.checkFailed') });
        if ('blocked' in again) return stopped({ phase: 'blocked', ...again.blocked });
        // An external wallet signs the re-timed copy only once the app has compared its decoding with
        // the one the user confirmed: the same or better goes on, anything worse shows the table
        // again before the wallet is asked, as at a late Continue. The private-key signer
        // applies the same rule itself.
        if ((w.adapter!.id !== 'local-key' || again.job.built.sign.length === 0) && !again.job.preconfirmed) {
          const confirmed = await confirmInApp(id, { ...again.job, retimed: true }, again.decoded);
          if ('phase' in confirmed) return stopped(confirmed);
          final = confirmed;
        } else final = again.job;
      }
    }
    const { built } = final;
    // The tokens this transaction takes, places or spends were acquired by the user's own action, so
    // their creator-hosted logos load from now on (data/logo-gate.ts). A re-timed copy names the same.
    logoGate.remember(actedTokens(checked.decoded));
    const { records } = await recordAccepted(services, w, built, txid, final.label);
    set(id, { phase: 'submitted', txid, confirmed: 'waiting' });
    void (async () => {
      let ok = false;
      let answered = false;
      try {
        ok = (await waitForAcceptance(services.node, expectedOutputs(services.sdk, services.config.network, built.tx), { timeoutMs: ACCEPTANCE_TIMEOUT_MS, signal: abort.current.signal })).accepted;
        answered = true;
      } catch {
        ok = false;
      }
      set(id, { phase: 'submitted', txid, confirmed: ok ? 'confirmed' : 'unconfirmed' });
      // A direct fill the node accepted whose outputs never reached its UTXO set lost the race after
      // acceptance. It reads as not filled until the indexer lists its txid.
      if (!ok && answered && !abort.current.signal.aborted) w.takes?.setStatus(built.tx.id, 'dropped', ['accepted'], { reason: 'race' });
      // An accepted transaction's line goes after ACCEPTED_CLEAR_MS, unless a later send replaced
      // it. An unconfirmed one or an error stays.
      if (ok) setTimeout(() => set(id, null), ACCEPTED_CLEAR_MS);
    })();
    return { status: 'submitted', txid, records };
  };

  return {
    status,
    send,
    stop: (text, raw, code = 'plan') => set(++seq.current, { phase: 'blocked', code, text, raw }),
    clear: () => set(++seq.current, null),
    decide: (ok) => {
      const a = answer.current;
      answer.current = null;
      a?.(ok);
    },
  };
}

/**
 * How often an auction whose start passed by the time it was signed (`clock-moved`) is re-timed
 * and signed again before the reason is shown. Each attempt gives it a longer lead
 * (RETIME_LEAD_DAA, 3 s more each time, and at least the time the failed signature took plus
 * that, see signing-time.ts `retimeLead`). So a slow link or a slow approver in the wallet gets
 * there within a few attempts.
 */
const CLOCK_RETRIES = 3;

const PHASE_TEXT: Record<'checking' | 'confirming' | 'signing' | 'sending', string> = {
  checking: 'send.checking', confirming: 'send.confirming', signing: 'send.signing', sending: 'send.sending',
};

/**
 * One order of the table: its title, token and terms, as the signer frame draws it. An if-done
 * entry's committed exit is nested below it.
 */
function OrderTable(props: { order: SummaryOrder; testid: string; cell: string; live: Live }) {
  const o = props.order;
  return (
    <section class="send-order" data-testid={props.testid}>
      <h3><span key={o.title}>{o.title}</span></h3>
      <p class="send-token"><span key={o.token}>{o.token}</span></p>
      <dl class="send-lines">
        {o.rows.map((r, i) => (
          <div class={`send-line${props.live.flash(`${props.cell}:r:${i}`)}`} key={i}>
            <dt><span key={r.label}>{r.label}</span></dt>
            <dd {...(r.daa ? { 'data-daa': r.daa } : {})}>{r.daa ? <TimeValue daa={BigInt(r.daa)} value={r.value} now={props.live.daa} witness={props.live.witness} /> : <span key={r.value}>{unitParts(r.value, true)}</span>}</dd>
          </div>
        ))}
      </dl>
      {o.exit ? <OrderTable order={o.exit} testid={`${props.testid}-exit`} cell={`${props.cell}:x`} live={props.live} /> : null}
    </section>
  );
}

/** What the open popup follows: the cells to flash (their class) and the node's DAA score now. */
interface Live {
  flash(cell: string): string;
  daa: bigint | null;
  witness: SendStatus['witness'];
}

/**
 * A start or an expiry: "in 28 s" from the clock, with the DAA score below. Without a clock it is
 * the row's own text.
 */
function TimeValue(props: { daa: bigint; value: string; now: bigint | null; witness?: SendStatus['witness'] }) {
  if (props.now === null) return <span key={props.value}>{props.value}</span>;
  const rel = untilWords(props.daa, props.now, {
    now: t('signer.rel.now'),
    s: (n) => t('signer.rel.s', { n }),
    min: (n) => t('signer.rel.min', { n }),
    h: (n) => t('signer.rel.h', { n }),
    d: (n) => t('signer.rel.d', { n }),
  });
  return (
    <>
      <span class="send-rel" key={rel}>{rel}</span>
      <span class="send-daa" key={props.daa.toString()}>{t('signer.rel.daa', { daa: props.daa.toString() })}</span>
      {props.witness && props.witness !== 'agreed' ? <span class="send-daa" data-testid="confirm-time-witness">{t(`confirm.f.mark.${props.witness}`)}</span> : null}
    </>
  );
}

/**
 * The final confirmation the app shows before an external wallet gets the transaction. It is the
 * private-key signer's table (the net effect, what is locked, the fee, each order's terms) with
 * Cancel and Continue in wallet.
 */
function ConfirmPopup(props: { status: SendStatus; onAnswer(ok: boolean): void }) {
  const { config } = useServices();
  const st = props.status;
  const s = st.table!;
  // Held after a plan worse for the user: re-rendered when the hold ends.
  const [, tick] = useState(0);
  const held = (st.holdUntil ?? 0) > Date.now();
  useEffect(() => {
    if (!held) return;
    const timer = setTimeout(() => tick((n) => n + 1), (st.holdUntil ?? 0) - Date.now() + 10);
    return () => clearTimeout(timer);
  }, [st.holdUntil, held]);
  const changed = new Set(st.changed ?? []);
  // A changed cell flashes. Its class carries the plan's count, so the next change restarts it.
  const live: Live = { flash: (cell) => (changed.has(cell) ? ` send-changed send-changed-${(st.rev ?? 0) % 2}` : ''), daa: st.daa ?? null, witness: st.witness ?? null };
  return (
    <Modal
      // "Confirm order" is what this screen is, and the wallet it goes to next is the subtitle.
      title={<><span>{t('send.confirmTitle')}</span>{st.walletLabel ? <span class="send-via" data-testid="confirm-order-via">{t('send.via', { wallet: st.walletLabel })}</span> : null}</>}
      onClose={() => props.onAnswer(false)}
      data-testid="confirm-order"
      footer={
        <>
          <Button onClick={() => props.onAnswer(false)} data-testid="confirm-order-cancel"><span>{t('common.cancel')}</span></Button>
          <Button variant="primary" onClick={() => props.onAnswer(true)} disabled={held} data-testid="confirm-order-ok" data-autofocus><span>{t('send.continueInWallet')}</span></Button>
        </>
      }
    >
      <div class="send-confirm">
        <h2 data-testid="confirm-order-title"><span key={s.title}>{s.title}</span></h2>
        {/* one site serves both networks, and the wallet's popup may not say which: mainnet says the funds are real */}
        <p class={`send-net${config.network === 'mainnet' ? ' send-net-main' : ''}`} data-testid="confirm-order-network" data-network={config.network}>{t(config.network === 'mainnet' ? 'signer.network.mainnet' : 'signer.network.other', { network: config.network })}</p>
        {/* what to know before continuing (an order below the minimum value never fills ...): a warning callout above the figures, not a bullet under them */}
        {st.notes?.length ? (
          <aside class="send-warn" role="note" data-testid="confirm-order-notes">
            <ul>
              {st.notes.map((n, i) => (
                <li key={i} data-testid="confirm-order-note">{n}</li>
              ))}
            </ul>
          </aside>
        ) : null}
        <dl class="send-lines" data-testid="confirm-order-summary">
          {s.lines.map((l, i) => (
            <div class={`send-line ${l.dir ?? ''}${live.flash(`l:${i}`)}`} key={i}>
              <dt><span key={l.label}>{l.label}</span></dt>
              <dd class={l.mono ? 'send-mono' : undefined}><span key={l.value}>{l.mono ? l.value : unitParts(l.value, true)}</span></dd>
            </div>
          ))}
          <div class={`send-line send-fee${live.flash('fee')}`}>
            <dt><span>{t('signer.fee')}</span></dt>
            <dd data-testid="confirm-order-fee"><span key={s.fee}>{s.fee}</span></dd>
          </div>
          {s.unsignedKas ? (
            <div class="send-line send-fee send-unsigned" data-testid="confirm-order-unsigned-kas">
              <dt class="muted"><span>{t('signer.unsignedKas')}</span></dt>
            </div>
          ) : null}
        </dl>
        {s.orders.map((o, i) => (
          <OrderTable order={o} testid={`confirm-order-order-${i}`} cell={`o:${i}`} live={live} key={i} />
        ))}
        {st.identity?.length ? (
          <dl class="send-lines send-identity" data-testid="confirm-order-identity">
            {st.identity.map((r) => (
              <div class="send-line" key={r.id} data-testid="confirm-order-identity-row" data-row={r.id} data-tone={r.tone}>
                <dt><span>{r.label}</span></dt>
                <dd><span>{unitParts(r.value, true)}</span>{r.detail ? <small class="muted">{r.detail}</small> : null}</dd>
              </div>
            ))}
          </dl>
        ) : null}
        {s.problems > 0 ? <p class="send-problems" data-testid="confirm-order-problems"><span>{t(s.problems === 1 ? 'signer.problems.one' : 'signer.problems.other', { count: s.problems, codes: s.problemCodes.join(', ') })}</span></p> : null}
      </div>
    </Modal>
  );
}

/**
 * One compact line: progress, the submitted transaction, or why nothing was sent. `lead` prefixes
 * it (a ladder's "Level 2 of 3"). It also holds the final confirmation popup of an external wallet
 * while the send waits for it, unless `popup` is false (the caller opens it).
 */
export function SendStatusLine(props: { sender: Sender; lead?: string | null; popup?: boolean; 'data-testid'?: string }) {
  const { config } = useServices();
  const wallet = useWallet();
  const s = props.sender.status;
  if (!s) return null;
  const busy = sendBusy(s);
  const bad = s.phase === 'blocked' || s.phase === 'failed';
  let body;
  if (busy) {
    body = (
      <>
        <Spinner /> <span class="send-text" key={s.phase + (s.waiting ? '-wait' : '')}>{t(s.waiting ? 'send.waitWallet' : PHASE_TEXT[s.phase as keyof typeof PHASE_TEXT], { wallet: wallet.info?.label || t('send.yourWallet') })}</span>
      </>
    );
  } else if (s.phase === 'submitted' && s.txid) {
    const state = s.confirmed ?? 'waiting';
    body = (
      <>
        <span class="send-text" data-testid="tx-status" data-status={state === 'waiting' ? 'submitted' : state}>
          <span key={state}>{t(`send.submitted.${state}`)}</span>
        </span>{' '}
        <CopyText value={s.txid} href={explorerTxUrl(config, s.txid)} data-testid="tx-id" />
      </>
    );
  } else {
    body = (
      <>
        <span class="send-text" data-testid="send-error" data-code={s.code ?? ''}>
          <span key={s.text ?? ''}>{s.text ?? ''}</span>
        </span>
        <RawDetails text={s.raw} />
      </>
    );
  }
  return (
    <div class={`send send-${s.phase}`} data-testid={props['data-testid'] ?? 'send-status'} data-phase={s.phase} {...(s.confirmed ? { 'data-confirmed': s.confirmed } : {})} role={bad ? 'alert' : 'status'} aria-live="polite">
      {props.lead ? <span class="send-lead">{props.lead}</span> : null}
      {body}
      {props.popup !== false && s.phase === 'confirming' && s.table ? <ConfirmPopup status={s} onAnswer={props.sender.decide} /> : null}
    </div>
  );
}

/**
 * The red toast of a send that stopped (notify/failure-toast.ts). Once the action using `sender`
 * is over (`busy` false, so a retry within it or a direct fill's lost race taken again raises
 * none), a stopped status other than the app's own Cancel raises one error toast
 * "<heading>: <reason>" at the top right. Identical ones are counted on it (kit/toast-store.ts). A
 * later send of the same sender that goes through takes it away. It is for a sender whose status
 * is shown in a form (the order ticket). A flow's card shows its own failure.
 */
export function useSendFailureToast(status: SendStatus | null, busy: boolean, heading: string): void {
  const said = useRef<SendStatus | null>(null);
  const toast = useRef(0);
  useEffect(() => {
    if (busy || !status || status === said.current) return;
    said.current = status;
    if (status.phase === 'submitted') {
      if (toast.current) toasts.dismiss(toast.current);
      toast.current = 0;
      return;
    }
    const text = failureToast(heading, status, t('confirm.failedOther'));
    if (text) toast.current = showToast(text, 'error');
  }, [status, busy]);
}

/**
 * The send status inside a form (the order ticket): what a click is doing, in the flow of the
 * form, never over it. Why a click stopped is not shown here, because a red box broke the
 * ticket's layout. The red toast at the top right says it (`useSendFailureToast`). The stopped
 * line stays in the document, hidden, as the state of the last click (its phase and code). A
 * submitted transaction is not shown here either: `SendStatusToast` with `only="submitted"`
 * carries it to the notifications. The final confirmation popup of an external wallet opens over
 * the page.
 */
export function SendStatusInline(props: { sender: Sender; lead?: string | null; 'data-testid'?: string }) {
  const s = props.sender.status;
  if (!s || s.phase === 'submitted') return null;
  const popup = s.phase === 'confirming' && s.table && typeof document !== 'undefined' ? createPortal(<ConfirmPopup status={s} onAnswer={props.sender.decide} />, document.body) : null;
  const line = <SendStatusLine sender={props.sender} lead={props.lead ?? null} popup={false} {...(props['data-testid'] ? { 'data-testid': props['data-testid'] } : {})} />;
  if (!sendBusy(s)) return <div hidden class="send-stopped">{line}</div>;
  return (
    <>
      {line}
      {popup}
    </>
  );
}

/**
 * The send status as a card of the notifications at the top right (the toast host,
 * kit/Toast.tsx), with the same structure as theirs. It shows what an order click is doing, the
 * submitted transaction, or why nothing was sent. The form under it never moves. The card is
 * dismissed with its x once the send is over. An accepted order's card goes by itself a minute
 * after its block. Without a host (a page with no app shell) it is shown in place.
 * `only="submitted"` makes the card carry the submitted transaction alone (its id, Copy, and then
 * whether a block took it). The progress and the reasons are the form's (`SendStatusInline`).
 */
export function SendStatusToast(props: { sender: Sender; lead?: string | null; only?: 'submitted'; 'data-testid'?: string }) {
  const [host, setHost] = useState<HTMLElement | null>(null);
  useEffect(() => setHost(document.querySelector<HTMLElement>('[data-testid="toast-host"]')), []);
  const s = props.sender.status;
  if (!s || (props.only === 'submitted' && s.phase !== 'submitted')) return null;
  // A transaction the network has not taken into a block after the wait is not a success yet.
  const tone = s.phase === 'blocked' || s.phase === 'failed' ? 'error' : s.phase === 'submitted' ? (s.confirmed === 'unconfirmed' ? 'warn' : 'ok') : 'info';
  const card = (
    <div class={`toast toast-${tone} send-toast`} data-testid="send-toast">
      <div class="grow wrap-anywhere">
        <SendStatusLine sender={props.sender} lead={props.lead ?? null} {...(props['data-testid'] ? { 'data-testid': props['data-testid'] } : {})} />
      </div>
      {sendBusy(s) ? null : (
        <Button small variant="ghost" onClick={() => props.sender.clear()} aria-label={t('common.dismiss')} data-testid="send-toast-dismiss">
          {'×'}
        </Button>
      )}
    </div>
  );
  return host ? createPortal(card, host) : card;
}
