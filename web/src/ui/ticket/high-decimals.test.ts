// Tokens of more than 9 decimals quote per 10^9 base units, so their prices and tips have a step of
// 10^(decimals-9) sompi per whole token (R10E-2).
import { describe, expect, it } from 'vitest';
import { buildIntent, deltaInfo, formatPrice, priceInfo, statePriceOfTokenPrice, tipInfo } from './form-state';
import { form } from './ticket-fixtures';

const ctxOf = (decimals: number) => ({ decimals, scale: 10n ** BigInt(Math.min(decimals, 9)), tick: 1n });
const D8 = ctxOf(8);
const D12 = ctxOf(12);
const D18 = ctxOf(18);

describe('a link price per whole token fills the ticket only when it is exact', () => {
  it('8 decimals: the identity', () => {
    expect(statePriceOfTokenPrice(100_000n, D8)).toBe(100_000n);
    expect(formatPrice(100_000n, D8)).toBe('0.001');
  });

  it('12 decimals: on the 1000-sompi grid it fills the same price, off it nothing', () => {
    const p = statePriceOfTokenPrice(100_000n, D12)!; // 0.001 KAS per token
    expect(p).toBe(100n);
    expect(formatPrice(p, D12)).toBe('0.001');
    expect(statePriceOfTokenPrice(1_500n, D12)).toBeNull(); // 0.000015 KAS: not on the grid
  });

  it('18 decimals: a sale at 0.001 KAS is refused instead of prefilling 1,000,000 KAS', () => {
    expect(statePriceOfTokenPrice(100_000n, D18)).toBeNull();
    const p = statePriceOfTokenPrice(2_000_000_000n, D18)!; // 20 KAS per token
    expect(p).toBe(2n);
    expect(formatPrice(p, D18)).toBe('20');
    expect(statePriceOfTokenPrice(0n, D18)).toBeNull();
  });
});

describe('a price or a tip off the step says the step', () => {
  it('8 decimals: a tip in sompi is never rounded', () => {
    expect(tipInfo('0.00000001', 'sell', D8)).toMatchObject({ rounded: false, step: '0.00000001' });
    expect(priceInfo('0.00000001', 'sell', D8)).toMatchObject({ rounded: false, step: '0.00000001' });
  });

  it('12 decimals: the step is 0.00001 KAS', () => {
    expect(tipInfo('0.00002', 'buy', D12)).toMatchObject({ rounded: false, perToken: '0.00002', step: '0.00001' });
    expect(tipInfo('0.000015', 'buy', D12)).toMatchObject({ rounded: true, step: '0.00001' });
    expect(priceInfo('0.000015', 'sell', D12)).toMatchObject({ rounded: true, perToken: '0.00002', step: '0.00001' });
    expect(priceInfo('0.000015', 'buy', D12)).toMatchObject({ rounded: true, perToken: '0.00001', step: '0.00001' });
  });

  it('18 decimals: the step is 10 KAS', () => {
    expect(tipInfo('20', 'buy', D18)).toMatchObject({ rounded: false, perToken: '20', step: '10' });
    const t = tipInfo('5', 'buy', D18)!;
    expect(t.rounded).toBe(true);
    expect(t.step).toBe('10');
    expect(t.perToken).toBe(formatPrice(t.price, D18, 'kas'));
    expect(tipInfo('4', 'buy', D18)).toMatchObject({ rounded: true, perToken: '0', step: '10' });
    expect(priceInfo('15', 'sell', D18)).toMatchObject({ rounded: true, perToken: '20', step: '10' });
  });
});

describe('a trail or ladder distance off the step says the step (R10bH-2)', () => {
  it('8 decimals: a distance in sompi is never rounded', () => {
    expect(deltaInfo('trail.gap', '0.00000001', 'sell', D8)).toMatchObject({ rounded: false, step: '0.00000001' });
    expect(deltaInfo('ladder.step', '0.00000001', 'sell', D8)).toMatchObject({ rounded: false, step: '0.00000001' });
  });

  it('a step off the tick is rounded to the tick, a gap is not ticked', () => {
    const ticked = { ...D8, tick: 100n };
    expect(deltaInfo('trail.step', '0.0000015', 'sell', ticked)).toMatchObject({ rounded: true, perToken: '0.000002', step: '0.000001' });
    expect(deltaInfo('trail.gap', '0.0000015', 'sell', ticked)).toMatchObject({ rounded: false, step: '0.00000001' });
  });

  it('18 decimals: a 4 KAS gap rounds to 0 and a 6 KAS gap to 10, and the hint says so', () => {
    expect(deltaInfo('trail.gap', '4', 'sell', D18)).toMatchObject({ rounded: true, perToken: '0', step: '10' });
    expect(deltaInfo('exit.trail.gap', '6', 'buy', D18)).toMatchObject({ rounded: true, perToken: '10', step: '10' });
    expect(deltaInfo('ladder.step', '20', 'sell', D18)).toMatchObject({ rounded: false, perToken: '20', step: '10' });
  });

  it('the distance shown is the distance built', () => {
    for (const ctx of [D8, D12, D18]) {
      const f = form('trailingStop', 'sell', { amount: '4', stop: '200', 'trail.step': '15', 'trail.gap': '26' });
      const built = buildIntent(f, ctx).intent as { trail?: { step: bigint; gap: bigint } } | null;
      expect(built?.trail?.step).toBe(deltaInfo('trail.step', '15', 'sell', ctx)!.price);
      expect(built?.trail?.gap).toBe(deltaInfo('trail.gap', '26', 'sell', ctx)!.price);
    }
  });
});
