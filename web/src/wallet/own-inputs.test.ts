// Which inputs spend the key's own orders and holdings (wallet/own-inputs.ts), for what the store
// of previous transactions keeps.
import { describe, expect, it } from 'vitest';
import { loadKobNode } from '../kob/wasm.node';
import { goldenRequest } from '../testing/golden';
import { MAKER_PK, OTHER_PK } from '../testing/fixtures';
import { unsignedInputs } from '../testing/prev-tx-fixtures';
import { ownInputs } from './own-inputs';

const kob = loadKobNode();

describe('the inputs of the key', () => {
  it("a cancel's unsigned custody is the key's when the order is", () => {
    const built = kob.build(goldenRequest('cancel.ask', MAKER_PK) as never);
    const unsigned = unsignedInputs(built);
    expect(unsigned.length).toBeGreaterThan(0);
    const own = ownInputs(kob, built, MAKER_PK);
    for (const i of unsigned) expect(own.has(i)).toBe(true);
    // another key holds none of them
    for (const i of unsigned) expect(ownInputs(kob, built, OTHER_PK).has(i)).toBe(false);
  });

  it("the resting order a take spends is its maker's, and no other key's", () => {
    // the golden maker's keys re-keyed to OTHER
    const built = kob.build(goldenRequest('take.ask.partial', OTHER_PK) as never);
    const unsigned = unsignedInputs(built);
    expect(unsigned.length).toBeGreaterThan(0);
    expect([...ownInputs(kob, built, MAKER_PK)].filter((i) => unsigned.includes(i))).toEqual([]);
    expect([...ownInputs(kob, built, OTHER_PK)].filter((i) => unsigned.includes(i)).length).toBeGreaterThan(0);
  });

  it('none without a key, or for a transaction that cannot be decoded', () => {
    const built = kob.build(goldenRequest('cancel.ask', MAKER_PK) as never);
    expect(ownInputs(kob, built, null).size).toBe(0);
    expect(ownInputs(kob, { ...built, plans: [] }, MAKER_PK).size).toBe(0);
  });
});
