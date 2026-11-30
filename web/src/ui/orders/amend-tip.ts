import { formatPrice, tipInfo } from '../ticket/form-state';

/**
 * The tip box of the amend dialog. It shows, reads and hints the tip the way the order ticket
 * does: KAS per whole token, read by the ticket's own `tipInfo`. A stored tip is sompi per `scale`
 * base units, so above 9 decimals it has a step of 10^(decimals-9) sompi per whole token.
 */
export interface AmendTipCtx {
  decimals: number;
  scale: bigint;
  tick: bigint;
}

/**
 * The context of the tip box. A token nothing names is priced per whole token of its `scale` base
 * units, as the dialog's price boxes show it, so there the tip is read as is.
 */
export const amendTipCtx = (decimals: number | undefined, scale: bigint): AmendTipCtx =>
  decimals === undefined ? { decimals: 0, scale: 1n, tick: 1n } : { decimals, scale, tick: 1n };

/** The stored tip as the text the box starts with. */
export const amendTipText = (tip: bigint, ctx: AmendTipCtx): string => formatPrice(tip, ctx, 'kas');

/**
 * The typed tip: the stored tip it builds, and the KAS per token and step to show when the text
 * was rounded to that step. Null when the text is not a tip.
 */
export function readAmendTip(text: string, ctx: AmendTipCtx): { tip: bigint; rounded: { price: string; step: string } | null } | null {
  const info = tipInfo(text, 'buy', ctx);
  if (!info) return null;
  return { tip: info.price, rounded: info.rounded ? { price: info.perToken, step: info.step } : null };
}
