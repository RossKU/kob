// An order under a RETIRED template of the cancel-only table (an older contract version,
// docs/spec/template-retirement.md): the wallet's record of a bid placed by an older build under
// `KobBid` b995661f. My orders resolves it on the node under that template's own script and shows
// its terms with the "older contract version — cancel only" badge; Cancel all counts it; Cancel
// builds its retired cancel, which the private-key signer decodes as "Cancel an order under an
// older contract version (cancel only)" with what returns to the wallet; the node accepts it
// (engine-validated).
import { mkdirSync, readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import type { Page } from '@playwright/test';
import { loadKobNode } from '../../src/kob/wasm.node';
import { test, expect, TEST_KEYS } from '../fixtures';
import { fund, gotoOrders, openMarket } from '../helpers/env';
import { confirmReceipt, readReceipt } from '../helpers/ticket';

test.use({ walletId: null, autoOpen: false });

const signer = (page: Page) => page.frameLocator('[data-testid="signer-frame"]');

async function connectKey(page: Page): Promise<void> {
  await page.getByTestId('wallet-connect-local-key').click();
  await expect(page.getByTestId('signer-overlay')).toBeVisible();
  await signer(page).getByTestId('signer-key').fill(TEST_KEYS.alice.secretKey);
  await signer(page).getByTestId('signer-connect').click();
  await expect(page.getByTestId('signer-overlay')).toBeHidden();
}

test('an order under an older contract version: shown cancel-only, counted by Cancel all, cancelled through its own template', async ({ appPage: page, mock }) => {
  await fund(mock);
  const seeded = await mock.post<{ covenant_id: string; txid: string; value: string; record: Record<string, unknown> }>('/mock/retired-order', { maker: 'alice' });
  const id = seeded.covenant_id;
  // the record the older build's wallet kept (localStorage of this origin)
  await page.addInitScript(([k, v]) => {
    try {
      if (!localStorage.getItem(k)) localStorage.setItem(k, v);
    } catch {
      /* no storage */
    }
  }, [`kob.records.v1:testnet-10:${TEST_KEYS.alice.pubkey}`, JSON.stringify({ [id]: seeded.record })] as const);
  await openMarket(page, mock, { connect: false });
  await connectKey(page);
  await gotoOrders(page);

  const row = page.getByTestId(`order-row-${id}`);
  await expect(row).toBeVisible({ timeout: 30_000 });
  await expect(row.getByTestId('order-cancel-only')).toHaveText('older contract version — cancel only');
  await expect(row.getByTestId('order-old-template')).toHaveCount(0);
  // its terms decode from the retired template's state (today's layout): a buy limit, live on the
  // node
  await expect(row).toHaveAttribute('data-live', '1', { timeout: 30_000 });
  await expect(row).toHaveAttribute('data-side', 'buy');
  await expect(row.getByTestId(`order-type-${id}`)).not.toHaveText(/unknown/i);
  await expect(row.getByTestId('order-price')).toBeVisible();
  // a working Cancel, and Cancel all counts it; nothing else is offered
  await expect(page.getByTestId(`order-cancel-${id}`)).toBeEnabled();
  await expect(page.getByTestId('orders-cancel-all')).toContainText('1');
  await expect(page.getByTestId(`order-replace-${id}`)).toHaveCount(0);
  await expect(page.getByTestId(`order-sweep-${id}`)).toHaveCount(0);

  await page.getByTestId(`order-cancel-${id}`).click();
  const shown = await readReceipt(page);
  expect(shown.from).toBe('signer');
  expect(shown.title).toBe('Cancel an order under an older contract version (cancel only)');
  expect(shown.labels).toContain('Closes order (older contract version)');
  expect(shown.orders).toEqual([]);
  expect(shown.problems).toBe(false);
  await confirmReceipt(page);

  // the node accepted it (the mock validates every submission in the engine): it spends the retired
  // order's UTXO, back to alice
  await expect.poll(async () => (await mock.submitted()).some((s) => (s.spent ?? []).some((x) => x.outpoint === `${seeded.txid}:0`)), { timeout: 30_000 }).toBe(true);
  const sub = (await mock.submitted()).find((s) => (s.spent ?? []).some((x) => x.outpoint === `${seeded.txid}:0`))!;
  expect(sub.created).toEqual([]);
  expect(sub.tx.inputs[0].utxo.covenantId).toBe(id);
  expect(sub.tx.outputs.some((o: { scriptPublicKey: string }) => o.scriptPublicKey === `000020${TEST_KEYS.alice.pubkey}ac`)).toBe(true);
});

test('an order under an older contract version that the node search does not find: stays in Open orders as unknown, Search again instead of a Cancel', async ({ appPage: page, mock }) => {
  await fund(mock);
  // alice's record of an ask placed by an older build under `KobAsk` 070bb3b2, whose order is not
  // on the node: its search over the continuations finishes without finding it
  const kob = loadKobNode();
  const golden = JSON.parse(readFileSync(fileURLToPath(new URL('../../../crates/kob-protocol/vectors/golden.json', import.meta.url)), 'utf8')) as { transactions: { name: string; built: { tx: Parameters<typeof kob.recoverOrders>[0] } }[] };
  const placed = kob.recoverOrders(golden.transactions.find((x) => x.name === 'create.ask')!.built.tx)[0]!;
  const order = placed.order as unknown as { kind: 'KobAsk'; state: Record<string, unknown> };
  const state = { ...order, state: { ...order.state, maker: TEST_KEYS.alice.pubkey } as Record<string, unknown> };
  const id = placed.covenantId;
  const rec = {
    version: 1, network: 'testnet-10', maker: TEST_KEYS.alice.pubkey, txid: null, output: null, covenantId: id, kind: 'KobAsk',
    templateHash: kob.retiredTemplates().find((x) => x.label === 'KobAsk 070bb3b2')!.hash, state: kob.encodeState(state as never), amount: String(state.state.amountLeft),
    custody: null, value: placed.value, deadline: null, placedAtUnix: String(Math.floor(Date.now() / 1000) - 3600), placedAtDaa: '900',
  };
  await page.addInitScript(([k, v]) => {
    try {
      if (!localStorage.getItem(k)) localStorage.setItem(k, v);
    } catch {
      /* no storage */
    }
  }, [`kob.records.v1:testnet-10:${TEST_KEYS.alice.pubkey}`, JSON.stringify({ [id]: rec })] as const);
  await openMarket(page, mock, { connect: false });
  await connectKey(page);
  await gotoOrders(page, 'open');
  const row = page.getByTestId(`order-row-${id}`);
  // a search that is not exhaustive proves nothing: the order stays in Open orders
  await expect(page.getByTestId(`order-not-found-why-${id}`)).toHaveText(/^Its current state was not found on the node/, { timeout: 30_000 });
  await expect(row).toHaveAttribute('data-status', 'unknown');
  await expect(page.getByTestId(`order-cancel-${id}`)).toHaveCount(0);
  await expect(page.getByTestId(`order-search-${id}`)).toBeEnabled();
  // the verdict is kept for a day, so the next load does not search again
  const key = `kob.notfound.v1:testnet-10:${id}`;
  await expect.poll(() => page.evaluate((k) => localStorage.getItem(k) !== null, key)).toBe(true);
  const shots = process.env.KOB_TAKE_HISTORY_SHOTS ?? '';
  if (shots) {
    mkdirSync(shots, { recursive: true });
    await page.evaluate(() => document.documentElement.setAttribute('data-theme', 'dark'));
    await page.getByTestId('orders-section').screenshot({ path: `${shots}/3-open-orders-search-again.png` });
  }
  // Search again drops it and asks the node once more
  await page.getByTestId(`order-search-${id}`).click();
  // busy while it searches, then ready again
  await expect(page.getByTestId(`order-search-${id}`)).toBeEnabled({ timeout: 30_000 });
  await expect(page.getByTestId(`order-not-found-why-${id}`)).toBeVisible({ timeout: 30_000 });
  // not in Order history
  await page.getByTestId('orders-tab-history').click();
  await expect(page.getByTestId(`order-row-${id}`)).toHaveCount(0);
});
