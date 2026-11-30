import { describe, expect, it } from 'vitest';
import { scaleOfDecimals } from '../kit';
import { tipInfo } from '../ticket/form-state';
import { amendTipCtx, amendTipText, readAmendTip } from './amend-tip';

// The amend dialog's tip box shows, reads and hints the tip as the ticket does (R10bH-1).
describe('amend dialog tip box', () => {
  for (const d of [0, 8, 9, 12, 18]) {
    const scale = scaleOfDecimals(d);
    const ctx = amendTipCtx(d, scale);
    const tctx = { decimals: d, scale, tick: 1n };

    it(`${d} decimals: the shown tip reads back to the stored tip`, () => {
      for (const tip of [0n, 1n, 7n, 100n, 123_456_789n]) {
        const text = amendTipText(tip, ctx);
        const back = readAmendTip(text, ctx);
        expect(back?.tip).toBe(tip);
        expect(back?.rounded).toBeNull();
        // the same number the ticket would build from that text
        expect(tipInfo(text, 'buy', tctx)?.price).toBe(tip);
      }
    });

    it(`${d} decimals: a typed tip builds what the ticket builds, with its hint`, () => {
      for (const text of ['0', '0.001', '0.00000001', '1.5', '7']) {
        const mine = readAmendTip(text, ctx);
        const ticket = tipInfo(text, 'buy', tctx);
        expect(mine?.tip).toBe(ticket?.price);
        expect(mine?.rounded !== null).toBe(ticket?.rounded);
        if (mine?.rounded) expect(mine.rounded).toEqual({ price: ticket!.perToken, step: ticket!.step });
      }
    });
  }

  it('12 decimals: the stored tip is KAS per token, not per 10^9 base units', () => {
    const ctx = amendTipCtx(12, scaleOfDecimals(12));
    // 100 sompi per 10^9 base units is 0.001 KAS per whole token
    expect(amendTipText(100n, ctx)).toBe('0.001');
    expect(readAmendTip('0.002', ctx)).toEqual({ tip: 200n, rounded: null });
    // off the step of 0.00001 KAS: rounded, and the hint says to what
    expect(readAmendTip('0.000001', ctx)).toEqual({ tip: 0n, rounded: { price: '0', step: '0.00001' } });
  });

  it('a token nothing names: the tip is read as is, per its scale', () => {
    const ctx = amendTipCtx(undefined, 100_000_000n);
    expect(amendTipText(12_345n, ctx)).toBe('0.00012345');
    expect(readAmendTip('0.00012345', ctx)).toEqual({ tip: 12_345n, rounded: null });
  });

  it('refuses text that is not a tip', () => {
    const ctx = amendTipCtx(8, scaleOfDecimals(8));
    expect(readAmendTip('1,5', ctx)).toBeNull();
    expect(readAmendTip('-1', ctx)).toBeNull();
  });
});
