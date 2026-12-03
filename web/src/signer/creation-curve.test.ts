// The private-key signer's check of a creation whose genesis places a sell curve: the claimed curve
// is re-derived from its state, and a claim that leaves it out, names another maker or another
// output is refused.
import { describe, expect, it } from 'vitest';
import { defaultSaleForm } from '../kob/curve';
import { emptyIssueForm, planIssue } from '../kob/issue';
import type { KeyUtxo } from '../kob/types';
import { loadKobNode } from '../kob/wasm.node';
import { pubkeyOf } from '../testing/local-signer';
import { genesisClaimOf } from '../wallet/create';
import { creationSummary, curveSummaryLines } from './summary';

const kob = loadKobNode();
const KAS = 100_000_000n;
const maker = pubkeyOf('33'.repeat(32));
const utxo: KeyUtxo = { transactionId: '07'.repeat(32), index: 1, amount: (500n * KAS).toString(), blockDaaScore: '5000', pubkey: maker };
const plan = planIssue(kob, { ...emptyIssueForm(), name: 'Curve Coin', ticker: 'CURV', decimals: 8, supply: '1000000', sale: { ...defaultSaleForm(), mode: 'curve', keepPct: '10' } }, { funding: [utxo], maker, network: 'testnet-10' });
const clone = <T,>(x: T): T => JSON.parse(JSON.stringify(x)) as T;

describe('creation with a curve (signer frame)', () => {
  it('is summarised with the curve and the share on sale', () => {
    const s = creationSummary(kob, plan.prep, plan.built, maker, [], genesisClaimOf(plan.token, plan.curve));
    const line = (label: string) => s.lines.find((l) => l.label === label)?.value;
    expect(line('Sell on a curve')).toMatch(/^100 levels, /);
    expect(line('On your curve sell order')).toBe('900000 CURV');
    expect(line('To you')).toBe('+100000 CURV');
    expect(line('To other keys')).toBeUndefined();
  });

  it('refuses a claim without the curve, of another maker, or of another output', () => {
    expect(() => creationSummary(kob, plan.prep, plan.built, maker, [], genesisClaimOf(plan.token))).toThrow('claim');
    const other = clone(plan.curve!);
    other.state.state.maker = pubkeyOf('44'.repeat(32));
    expect(() => creationSummary(kob, plan.prep, plan.built, maker, [], genesisClaimOf(plan.token, other))).toThrow('claim');
    const moved = clone(plan.curve!);
    moved.output = 0;
    expect(() => creationSummary(kob, plan.prep, plan.built, maker, [], genesisClaimOf(plan.token, moved))).toThrow('claim');
  });
});

// The curve's prices are sompi per `scale` base units. The scale of a token of more than 9 decimals
// is 10^9, so every price is said per whole token after conversion.
describe('a created curve says its prices per whole token', () => {
  const curveLines = (lines: { label: string; value: string }[]) => lines.filter((l) => l.label.startsWith('Curve') || l.label === 'Sell on a curve').map((l) => `${l.label}: ${l.value}`);

  it('8 decimals: the state prices are per whole token as they are', () => {
    const s = creationSummary(kob, plan.prep, plan.built, maker, [], genesisClaimOf(plan.token, plan.curve));
    expect(curveLines(s.lines)).toEqual([
      'Sell on a curve: 100 levels, 0.00446132 to 0.02230663 KAS per token',
      'Curve: tokens per level: 9000 CURV',
      'Curve: average price if sold out: 0.01111111 KAS per token',
      'Curve: total if sold out: 9999.99999 KAS',
      'Curve: tip taken from every level: 0 KAS per token',
      'Curve: minimum fill: 2241.48906602 CURV',
      'Curve: KAS per token, level by level: 0.00446132 · 0.00453444 · 0.00460876 … 0.02194693 · 0.02230663',
    ]);
  });

  it('12 decimals at a scale of 10^9: each price is 1000 times its state value', () => {
    const TOKEN = 10n ** 12n;
    const state = { scale: '1000000000', table: ['100000000', '200000000'], tip: '1000000', levelSize: (5n * TOKEN).toString(), total: (10n * TOKEN).toString(), amountLeft: (10n * TOKEN).toString(), minFill: TOKEN.toString() };
    expect(curveLines(curveSummaryLines(state, 12, 'CURV'))).toEqual([
      'Sell on a curve: 2 levels, 1000 to 2000 KAS per token',
      'Curve: tokens per level: 5 CURV',
      'Curve: average price if sold out: 1500 KAS per token',
      'Curve: total if sold out: 15000 KAS',
      'Curve: tip taken from every level: 10 KAS per token',
      'Curve: minimum fill: 1 CURV',
      'Curve: KAS per token, level by level: 1000 · 2000',
    ]);
  });
});
