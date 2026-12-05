// What the private-key frame bounds in the terms of the orders it creates or continues.
//
// On chain anyone may refund an order once its expiry has passed, and the refunder keeps up to the
// order's `refundTip` of what it holds (KobBid.sil `refund`, and the refund of every other kind
// that has an expiry). An expiry of 0 has passed at once. The frame has no clock of its own and no
// chain data, so it cannot tell a past expiry from a future one. So the refund tip is what bounds
// the loss when a hostile app sets the expiry. The frame caps it on every order it creates or
// continues, which covers:
// - a placement, a ladder and the new orders of a cancel-replace;
// - an in-place amend, a sweep and a claim.
//
// Other fields that let someone else than the maker take value out of an order:
// - `topupTip` and `exitTopupTip` are capped by the protocol (`TOPUP_TIP_MAX`) at placement, and
//   an amend keeps them.
// - `keeperTip` is kept by whoever arms or moves an order's trigger, each time, out of what the
//   order holds. The frame cannot check that a trigger is not met already, so it caps the tip too.
//   The ticket lets the user type one, so a larger tip the user wants needs a wallet extension.
// - `tip` is part of the fill price, and the all-in price row shows it.
import type { SigningSummary } from '../kob/decode';
import type { OrderDescription } from '../kob/order-facts';
import { formatKas } from '../kob/units';
import { t } from '../i18n';

/**
 * The largest refund tip the frame signs on an order, 0.5 KAS. It bounds what a refunder may keep
 * of an order that is refundable as soon as it is on chain.
 *
 * The web planners set the token program's default (kob-protocol `data/keeper_tips.json` and
 * `data/pair_keeper_tips.json`, twice the measured refund fee). The largest default is 0.254 KAS,
 * a pair order of two KCC20KaspaCom_0_2_5 tokens, and 0.128 KAS for a KAS-quoted order. The cap
 * leaves about twice the largest default for a re-measured table. The tip of a single-fill IOC, FOK
 * or market order on a KAS market is raised for the network fee at placement, to at most 5% of its
 * value and this cap (kob/fee-policy.ts `scaledRefundTip`, whose `SCALED_REFUND_TIP_MAX` equals it).
 */
export const REFUND_TIP_CAP = 50_000_000n;

/**
 * The largest keeper tip the frame signs on an order, 0.5 KAS. It bounds what a keeper may keep
 * each time it arms or moves a trigger that the frame cannot check.
 *
 * The web planners default to the token program's keeper tip (the same tables, twice the measured
 * update fee): at most 0.047 KAS, a pair order of two KCC20KaspaCom_0_2_5 tokens. The cap is about
 * ten times that.
 */
export const KEEPER_TIP_CAP = 50_000_000n;

/** The orders of a description: the order and an if-done entry's committed exit. */
function withExit(d: OrderDescription): OrderDescription[] {
  return d.entry?.exit ? [d, d.entry.exit] : [d];
}

/**
 * Why the frame refuses the terms of an order the transaction creates or continues, or null. A
 * refund tip above `REFUND_TIP_CAP` and a keeper tip above `KEEPER_TIP_CAP` are refused.
 */
export function termsOverCap(s: SigningSummary): string | null {
  for (const o of s.orders) {
    for (const d of withExit(o.description)) {
      if (d.refundTip > REFUND_TIP_CAP) return t('signer.terms.refundTipCap', { tip: `${formatKas(d.refundTip)} KAS`, cap: `${formatKas(REFUND_TIP_CAP)} KAS` });
      const keeper = [d.trigger?.keeperTip ?? 0n, d.entry?.keeperTip ?? 0n].reduce((a, b) => (a > b ? a : b));
      if (keeper > KEEPER_TIP_CAP) return t('signer.terms.keeperTipCap', { tip: `${formatKas(keeper)} KAS`, cap: `${formatKas(KEEPER_TIP_CAP)} KAS` });
    }
  }
  return null;
}

/** Leaves of a description that the amend line names by their own words. */
const NAMED = new Set(['price', 'amountLeft', 'expiryDaa', 'tokenAmount']);
/** Leaves that hold sompi of KAS, shown in KAS. */
const KAS_LEAVES = new Set(['tip', 'refundTip', 'keeperTip', 'reservedKas', 'deliveryCarrier', 'exitCarrier']);

/** The leaves of a value as dotted paths. A null or an array is one leaf. */
function leaves(v: unknown, path: string, out: Map<string, string>): void {
  if (v !== null && typeof v === 'object' && !Array.isArray(v)) {
    for (const [k, x] of Object.entries(v as Record<string, unknown>)) leaves(x, path ? `${path}.${k}` : k, out);
    return;
  }
  const leaf = path.slice(path.lastIndexOf('.') + 1);
  out.set(path, v === null || v === undefined ? '-' : typeof v === 'bigint' && KAS_LEAVES.has(leaf) ? `${formatKas(v)} KAS` : Array.isArray(v) ? v.map(String).join(', ') : String(v));
}

/**
 * Every term of an order that differs between the spent state `was` and its continuation `now`,
 * as "field was → now", leaving out the price, amount and expiry that the amend line names in its
 * own words.
 */
export function changedTerms(was: OrderDescription, now: OrderDescription): string[] {
  const a = new Map<string, string>();
  const b = new Map<string, string>();
  leaves(was, '', a);
  leaves(now, '', b);
  const out: string[] = [];
  for (const k of new Set([...a.keys(), ...b.keys()])) {
    if (NAMED.has(k) || a.get(k) === b.get(k)) continue;
    out.push(t('signer.net.changeField', { field: k, was: a.get(k) ?? '-', now: b.get(k) ?? '-' }));
  }
  return out;
}
