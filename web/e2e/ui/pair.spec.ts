// Token/token pairs against the mock stack: the pair seed (`POST /mock/seed {pair: true}`:
// EXKCC/EXUSD with resting KobPair asks and a bid, a buy-first KobIfdPair entry, a KobCondPair sell
// stop and an EXUSD KAS book), reached from the token page's quote picker. The pair page shows the
// pair book (direct pair orders, if-done entries at their limit, the route through the two KAS
// books) and the UNIFIED order ticket with EXUSD as its quote: every order type of the KAS ticket,
// prices typed in EXUSD per EXKCC, tips in KAS. Pair orders are sent with the ticket's one button
// (the accepted transaction carries the pair, the token each side escrows, the price and the
// trigger rule), appear in My orders with their pair, what they hold of each token and (stops) the
// pair trigger rule, and are cancelled (custodies back to the wallet).
import { readFileSync } from 'node:fs';
import type { Page } from '@playwright/test';
import { test, expect, type MockClient } from '../fixtures';
import { TOKEN, connectWallet, fund, pickAsset } from '../helpers/env';
import { optionValues } from '../helpers/dropdown';
import { runFlow, openOrderRow } from '../helpers/orders';
import { fillFields, peekReceipt, pickType, placeOrderAndRead, waitReviewable, type ReceiptRead } from '../helpers/ticket';

test.use({ autoOpen: false });

const QUOTE = 'e7'.repeat(32);
/** EXUSD has 6 decimals: base units per whole EXUSD. */
const USD = 1_000_000n;
/** The 8-byte little-endian integer push of the state codec: 08 <u64 le> */
const pushInt = (v: bigint): string => '08' + Array.from({ length: 8 }, (_, i) => Number((v >> BigInt(8 * i)) & 0xffn).toString(16).padStart(2, '0')).join('');
/** The rows of the order table the confirmation showed for the order a placement created. */
const createdCard = (p: { receipt: ReceiptRead }): Record<string, string> => p.receipt.orders[0]!.rows;

/**
 * The example registry with EXKCC listed and a second listed KCC-20, EXUSD (6 decimals), matching
 * the mock pair seed.
 */
async function listPair(page: Page): Promise<void> {
  const reg = JSON.parse(readFileSync(new URL('../../../registry/tokens.example.json', import.meta.url), 'utf8'));
  for (const t of reg.templates) t.review_status = 'reviewed';
  const exkcc = reg.tokens.find((t: { ticker: string }) => t.ticker === 'EXKCC');
  exkcc.verified = true;
  reg.tokens.push({ ...exkcc, ticker: 'EXUSD', name: 'Example USD (fictional)', covenant_id: QUOTE, decimals: 6, display: { description: 'Fictional pair quote token of the e2e mock.' } });
  await page.route('**/registry/tokens.json', (route) =>
    route.fulfill({ status: 200, contentType: 'application/json', headers: { 'access-control-allow-origin': '*' }, body: JSON.stringify(reg) }),
  );
}

async function openPair(page: Page, mock: MockClient, o: { usd?: bigint } = {}): Promise<string> {
  await mock.seed({ pair: true });
  await fund(mock, 'alice');
  if (o.usd) await mock.giveTokens('alice', o.usd * USD, { token: 'EXUSD' });
  await listPair(page);
  const base = (await mock.token()).covenant_id;
  await page.goto(`/#/market/${base}`);
  await connectWallet(page);
  // The token page's quote picker leads to the pair view.
  await pickAsset(page, 'market-quote-select', QUOTE);
  await expect(page).toHaveURL(new RegExp(`#/market/${base}/${QUOTE}$`));
  await expect(page.getByTestId('market-pair')).toHaveAttribute('data-pair', 'EXKCC/EXUSD');
  await expect(page.getByTestId('order-ticket')).toBeVisible();
  return base;
}

const balanceOf = async (mock: MockClient, ticker: string) => BigInt((await mock.balance('alice')).tokens[ticker] ?? '0');

test('pair book (direct, entry, route) and a pair limit sell through the unified ticket, the accepted transaction, My orders and cancel', async ({ appPage: page, mock }) => {
  const base = await openPair(page, mock);
  const book = page.getByTestId('pair-book');
  await expect(book).toBeVisible();
  // Resting pair orders (direct), the buy-first if-done entry resting at its limit (entry) and the
  // route through both KAS books ("via KAS").
  await expect(book.locator('[data-testid="pair-level"][data-source="direct"][data-side="ask"]').last()).toHaveAttribute('data-price', '0.0505');
  await expect(book.locator('[data-testid="pair-level"][data-source="direct"][data-side="bid"]').first()).toHaveAttribute('data-price', '0.0495');
  await expect(book.locator('[data-testid="pair-level"][data-source="entry"][data-side="bid"]')).toHaveAttribute('data-price', '0.049');
  // The source is a bar at the row's left edge (the legend under the book says it once; the row's
  // title names it), never a chip on every row.
  await expect(book.locator('[data-testid="pair-level"][data-source="entry"]')).toHaveCount(1);
  await expect(book.locator('[data-testid="pair-level"][data-source="entry"]')).toHaveAttribute('title', /1 if-done pair entry order/);
  await expect(book.locator('[data-testid="pair-level"][data-source="route"]').first()).toBeVisible();
  await expect(book.locator('[data-testid="pair-level"][data-source="route"]').first()).toHaveAttribute('title', /implied through the two KAS books/);
  await expect(page.getByTestId('pair-via-kas')).toHaveCount(0);
  await expect(page.getByTestId('pair-legend')).toContainText('Via KAS');
  // The spread line is the KAS page's: mid, signed spread, signed percent (negative when the book
  // is crossed).
  await expect(book.getByTestId('pair-spread')).toHaveText(/^Mid [\d.,]+ · Spread -?[\d.,]+ \(-?[\d.]+%\)$/);
  // Fixed decimals per column (decimal points line up).
  const decimals = (texts: string[]) => new Set(texts.map((x) => (x.includes('.') ? x.split('.')[1]!.length : 0)));
  const priceTexts = await book.locator('[data-testid="pair-level"] .book-price').allTextContents();
  expect(priceTexts.length).toBeGreaterThan(3);
  expect(decimals(priceTexts).size).toBe(1);

  // The unified ticket: a limit sell of 2 EXKCC at 0.0515 EXUSD each (at least), prices typed in
  // EXUSD per EXKCC.
  const ticket = page.getByTestId('order-ticket');
  await expect(ticket).toHaveAttribute('data-type', 'limit');
  await pickType(page, 'limit', 'sell');
  await expect(ticket.getByTestId('order-available')).toHaveText('Available 100 EXKCC'); // a sell spends the base token
  await fillFields(page, { price: '0.0515', amount: '2' });
  await waitReviewable(page);

  // The indexer's live reads carry the cache bypass `_nc` right after the user's own action
  // (data/fresh.ts).
  const liveReads: string[] = [];
  page.on('request', (r) => {
    if (/\/v1\/(pairs\/[0-9a-f]+\/[0-9a-f]+\/book|orders|books)/.test(r.url())) liveReads.push(r.url());
  });
  const placed = await placeOrderAndRead(page, mock);
  expect(placed.views).toHaveLength(1);
  const view = placed.views[0];
  // The final confirmation: the pair order's table says the pair, what it escrows and the price in
  // EXUSD per EXKCC.
  expect(placed.receipt.title).toBe('Place order');
  expect(placed.receipt.orders[0]!.title).toBe('Sell limit order');
  expect(createdCard(placed)).toMatchObject({ Pair: 'sells EXKCC for EXUSD (prices in EXUSD per EXKCC)', 'Base tokens locked in the order': '2 EXKCC', 'Limit price': '0.0515 EXUSD per EXKCC' });
  expect(Object.values(createdCard(placed)), 'the least it receives, 2 x 0.0515').toContain('0.103 EXUSD');
  expect(view.contract).toBe('KobPair');
  // The pair sells EXKCC (side 1) for EXUSD. The price is EXUSD base units per whole EXKCC: 0.0515
  // EXUSD = 51_500, so the 2 EXKCC are worth 0.103 EXUSD.
  expect(view.state.state).toMatchObject({ side: '1', price: '51500', amountLeft: String(2n * TOKEN), custody: String(2n * TOKEN), sCovId: base, tCovId: QUOTE });
  expect((BigInt(view.state.state.amountLeft) * BigInt(view.state.state.price)) / TOKEN).toBe(103_000n);
  // The escrow: the 2 EXKCC sit in the order's one custody output.
  expect(placed.submission.token_outputs.filter((o) => o.role === 'custody').map((o) => o.amount)).toEqual([String(2n * TOKEN)]);
  expect(await balanceOf(mock, 'EXKCC')).toBe(98n * TOKEN);
  // The new direct ask shows up in the pair book (book:<EXKCC> / book:<EXUSD> trigger the refetch).
  await expect(book.locator('[data-testid="pair-level"][data-source="direct"][data-price="0.0515"]')).toHaveCount(1, { timeout: 15_000 });
  expect(liveReads.filter((u) => u.includes('_nc=')).length, 'the reads after the placement bypass any cache').toBeGreaterThan(0);

  // My orders: the pair, its price in EXUSD per EXKCC, the EXKCC it holds. Cancel returns the
  // custody.
  await page.getByTestId('pair-my-orders').click();
  await expect(page.getByTestId('orders-list')).toBeVisible();
  const id = view.covenant_id as string;
  const row = page.getByTestId(`order-row-${id}`);
  await expect(row).toHaveAttribute('data-type', 'limit');
  await expect(row).toHaveAttribute('data-side', 'sell');
  await expect(row.getByTestId('order-pair')).toHaveText('EXKCC/EXUSD');
  await expect(row.getByTestId('order-price')).toContainText('0.0515 EXUSD per EXKCC');
  await expect(row.getByTestId('order-pair-escrow-a')).toHaveText('2 EXKCC');
  await expect(row.getByTestId('order-allin')).toHaveCount(0);
  await page.getByTestId(`order-cancel-${id}`).click();
  const [step] = await runFlow(page, mock, null, { steps: 1 });
  expect(step!.submission.closed).toEqual([{ covenantId: id, entry: 'cancel', status: 'cancelled' }]);
  expect((await mock.order(id)).status).toBe('cancelled');
  expect(await balanceOf(mock, 'EXKCC')).toBe(100n * TOKEN);
});

test('a click on a pair book level prefills the ticket; a pair limit buy escrows EXUSD and is cancelled back', async ({ appPage: page, mock }) => {
  const base = await openPair(page, mock, { usd: 10n });
  const book = page.getByTestId('pair-book');
  // The page settles once the ticket has measured its form (--tk-fit): the row, and with it the
  // number of levels the book lists, changes then, so a click before it can land on the level that
  // moved under the pointer.
  await expect.poll(() => page.locator('.mkt-grid').evaluate((el) => (el as HTMLElement).style.getPropertyValue('--tk-fit'))).toMatch(/px$/);
  await page.waitForTimeout(500);
  // The best ask (0.0505 EXUSD per EXKCC): a click fills only the price, the ticket keeps its side
  // (Buy, chosen first).
  await page.getByTestId('order-side-buy').click();
  await book.locator('[data-testid="pair-level"][data-source="direct"][data-side="ask"]').last().click();
  const ticket = page.getByTestId('order-ticket');
  await expect(ticket).toHaveAttribute('data-side', 'buy');
  await expect(page.getByTestId('order-price')).toHaveValue('0.0505');
  // Below the book: a resting bid (no crossing auction), 1 EXKCC at 0.048 EXUSD.
  await fillFields(page, { price: '0.048', amount: '1' });
  await waitReviewable(page);
  const placed = await placeOrderAndRead(page, mock);
  expect(placed.receipt.orders[0]!.title).toBe('Buy limit order');
  expect(createdCard(placed)).toMatchObject({ Pair: 'buys EXKCC with EXUSD (prices in EXUSD per EXKCC)', 'Quote tokens locked in the order': '0.048001 EXUSD', 'Limit price': '0.048 EXUSD per EXKCC' });
  expect(Object.values(createdCard(placed)), 'the most it pays, 1 x 0.048').toContain('0.048 EXUSD');
  const view = placed.views[0];
  expect(view.contract).toBe('KobPair');
  // The pair buys EXKCC (side 2) with EXUSD: it escrows EXUSD, and 1 EXKCC at 48_000 EXUSD base
  // units costs 0.048 EXUSD.
  expect(view.state.state).toMatchObject({ side: '2', price: '48000', amountLeft: String(TOKEN), sCovId: QUOTE, tCovId: base });
  const escrow = BigInt(view.state.state.custody);
  expect(escrow).toBeGreaterThanOrEqual(48_000n);
  expect(placed.submission.token_outputs.filter((o) => o.role === 'custody').map((o) => o.amount)).toEqual([String(escrow)]);
  expect(await balanceOf(mock, 'EXUSD')).toBe(10n * USD - escrow);

  await page.getByTestId('pair-my-orders').click();
  const id = view.covenant_id as string;
  const row = page.getByTestId(`order-row-${id}`);
  await expect(row).toHaveAttribute('data-side', 'buy');
  await expect(row.getByTestId('order-pair-escrow-b')).toContainText('EXUSD');
  await page.getByTestId(`order-cancel-${id}`).click();
  const [step] = await runFlow(page, mock, null, { steps: 1 });
  expect(step!.submission.closed).toEqual([{ covenantId: id, entry: 'cancel', status: 'cancelled' }]);
  expect(await balanceOf(mock, 'EXUSD')).toBe(10n * USD);
});

test('a pair stop discloses the trigger rule (two KAS books or a resting pair order) in the final confirmation, the accepted transaction and My orders', async ({ appPage: page, mock }) => {
  const base = await openPair(page, mock);
  await pickType(page, 'stopMarket', 'sell');
  await fillFields(page, { amount: '1', stop: '0.046' });
  await waitReviewable(page);
  const placed = await placeOrderAndRead(page, mock);
  const rule = 'arms on fills implying a rate at or below 0.046 EXUSD per EXKCC: a resting sell of EXKCC and buy of EXUSD filled together (each rested 5 s), or a resting EXKCC pair sell at or below the stop';
  expect(createdCard(placed)['Pair trigger rule']).toContain(rule);
  const view = placed.views[0];
  expect(view.contract).toBe('KobCondPair');
  // The trigger rule on chain: a sell of EXKCC for EXUSD that arms at 0.046 EXUSD per EXKCC, once a
  // resting order has rested 5 s (50 DAA).
  expect(view.state.state).toMatchObject({ side: '1', stopPrice: '46000', armed: '0', minRestDaa: '50', sCovId: base, tCovId: QUOTE });

  await page.getByTestId('pair-my-orders').click();
  const id = view.covenant_id as string;
  const row = page.getByTestId(`order-row-${id}`);
  await expect(row).toHaveAttribute('data-type', 'stop');
  await expect(row.getByTestId('order-stop')).toContainText('0.046 EXUSD per EXKCC');
  await expect(row.getByTestId('order-pair-trigger')).toContainText('arms on fills implying a rate at or below 0.046 EXUSD per EXKCC');
  // Pair orders are replaced from the full pair ticket (no in-place amend in the protocol).
  await openOrderRow(page, id);
  await expect(row.getByTestId(`order-replace-${id}`)).toBeVisible();
  await page.getByTestId(`order-cancel-${id}`).click();
  const [step] = await runFlow(page, mock, null, { steps: 1 });
  expect(step!.submission.closed).toEqual([{ covenantId: id, entry: 'cancel', status: 'cancelled' }]);
});

test('an IFD pair (buy first): the exit it commits to in the final confirmation, the entry in My orders, a fill books its exit as one position, the position cancel', async ({ appPage: page, mock }) => {
  const base = await openPair(page, mock, { usd: 10n });
  await pickType(page, 'ifd', 'buy');
  await fillFields(page, { amount: '2', price: '0.048', 'exit.takeProfit': '0.055' });
  await waitReviewable(page);
  const placed = await placeOrderAndRead(page, mock);
  expect(createdCard(placed)).toMatchObject({ 'Entry limit price': '0.048 EXUSD per EXKCC', 'Quote tokens locked in the order': '0.096 EXUSD' });
  expect(placed.receipt.orders[0]!.exit?.rows, 'the exit it commits to is shown').toMatchObject({ 'Take-profit price': '0.055 EXUSD per EXKCC' });
  const entry = placed.views[0];
  expect(entry.contract).toBe('KobIfdPair');
  // The entry buys EXKCC (A) with EXUSD (B), which it escrows. The exit it commits to is the
  // maker's take-profit (55_000) over the same two tokens.
  expect(entry.state.state).toMatchObject({ side: '2', price: '48000', amountLeft: String(2n * TOKEN), aCovId: base, bCovId: QUOTE });
  expect(placed.submission.token_outputs.filter((o) => o.role === 'custody').map((o) => o.amount)).toEqual([entry.state.state.custody]);
  const exit = entry.state.state.exitState as string;
  expect(exit.startsWith('20' + entry.maker), 'exit template owner').toBe(true);
  expect(exit).toContain(base);
  expect(exit).toContain(QUOTE);
  expect(exit).toContain(pushInt(55_000n));
  const id = entry.covenant_id as string;

  // A fill of 1 EXKCC books the entry's exit (a KobCondPair take-profit holding the bought EXKCC).
  await mock.fill(id, TOKEN);
  await page.getByTestId('pair-my-orders').click();
  const position = page.locator(`[data-testid^="position-"][data-kind]`).first();
  await expect(position).toBeVisible({ timeout: 15_000 });
  await expect(position.getByTestId('position-token')).toHaveText('EXKCC/EXUSD');
  await expect(position.getByTestId('position-entry-price')).toContainText('0.048 EXUSD per EXKCC');
  await expect(position.getByTestId('position-exit-prices')).toContainText('0.055 EXUSD per EXKCC');
  await expect(position.getByTestId(`order-row-${id}`)).toHaveAttribute('data-type', 'ifd');
  // The exit holds the EXKCC the fill bought.
  await expect(position.locator('[data-testid^="order-row-"][data-type="take-profit"] [data-testid="order-pair-escrow-a"]')).toHaveText('1 EXKCC');
  await position.locator('[data-testid^="position-cancel-"]').click();
  const [step] = await runFlow(page, mock, null, { steps: 1 });
  expect(step!.submission.closed.map((c: { status: string }) => c.status)).toEqual(['cancelled', 'cancelled']);
  // The escrow left and the exit's EXKCC are back.
  expect(await balanceOf(mock, 'EXKCC')).toBe(101n * TOKEN);
});

test('the pair ticket offers every order type of the KAS ticket in the same layout (prices in EXUSD per EXKCC, tips in KAS)', async ({ appPage: page, mock }) => {
  const base = await openPair(page, mock, { usd: 10n });
  const types = async () => optionValues(page.getByTestId('order-type'));
  const pairTypes = await types();
  expect(pairTypes.length).toBeGreaterThan(15);
  const labels = async () => (await page.getByTestId('order-ticket').locator('.tk-form > .field > label').allTextContents());
  const pairLabels = await labels();
  // The price is typed in EXUSD per EXKCC, the tip in KAS per EXKCC.
  await expect(page.locator('.field', { has: page.getByTestId('order-price') }).locator('.tk-unit')).toHaveText('EXUSD');
  await expect(page.locator('.field', { has: page.getByTestId('order-price') }).locator('.tk-unit')).toHaveAttribute('title', 'EXUSD per EXKCC');
  await expect(page.getByTestId('order-ticket').locator('.tk-form')).toContainText('KAS per EXKCC');
  // A pair market buy / sell, an OCO and a trailing stop plan on the pair too.
  for (const [type, side, values] of [
    ['market', 'buy', { amount: '1' }],
    ['oco', 'sell', { amount: '1', takeProfit: '0.06', stop: '0.045' }],
    ['trailingStop', 'sell', { amount: '1', stop: '0.045', 'trail.step': '0.001', 'trail.gap': '0.002' }],
    ['dutch', 'sell', { amount: '1', price: '0.07', priceEnd: '0.06', duration: '10' }],
  ] as const) {
    await pickType(page, type, side);
    await fillFields(page, values);
    await waitReviewable(page); // the pair planner accepts it
  }
  // The KAS ticket of the same token lists the same order types and the same labels (units in
  // brackets apart).
  await page.goto(`/#/market/${base}`);
  await expect(page.getByTestId('order-ticket')).toBeVisible();
  expect(await types()).toEqual(pairTypes);
  const strip = (xs: string[]) => xs.map((x) => x.replace(/ \(.*\)$/, ''));
  expect(strip(await labels())).toEqual(strip(pairLabels));
});

test('a pair sell budgets its fills like a buy: "Fills to fund" reaches the planner; the KAS sell has no such field', async ({ appPage: page, mock }) => {
  const base = await openPair(page, mock);
  await pickType(page, 'limit', 'sell');
  // 2 EXKCC with a minimum fill of 0.5: four possible fills, two funded -> after one partial fill
  // the rest fills only in full a resting pair sell is Each fill by default: it funds its
  // deliveries per fill.
  await fillFields(page, { price: '0.0515', amount: '2', minFill: '0.5', maxFills: '2' });
  await waitReviewable(page);
  const limited = (await peekReceipt(page)).lines['Locked in orders']!;
  // The planner's info note is not shown. What "Fills to fund" changes is the KAS the order locks
  // for its deliveries.
  await expect(page.getByTestId('order-issue-PAIR_FILLS_LIMITED')).toHaveCount(0);
  // One delivery per possible fill: the extra deliveries lock more KAS.
  await fillFields(page, { maxFills: '4' });
  await waitReviewable(page);
  const full = (await peekReceipt(page)).lines['Locked in orders']!;
  const kas = (text: string) => parseFloat(text.replace(/[^\d.]/g, ''));
  expect(kas(full)).toBeGreaterThan(kas(limited));
  expect(await mock.submitted(false), 'peeking sends nothing').toHaveLength(0);
  // The KAS ticket of the same token: a sell has no fills to fund.
  await page.goto(`/#/market/${base}`);
  await pickType(page, 'limit', 'sell');
  await expect(page.getByTestId('field-maxFills')).toHaveCount(0);
  await page.getByTestId('order-side-buy').click();
  // A KAS buy is Each fill by default (a carrier per fill, the Fills box). Collected is one
  // carrier, no Fills box.
  await expect(page.getByTestId('field-maxFills')).toHaveCount(1);
  await fillFields(page, { delivery: 'collected' });
  await expect(page.getByTestId('field-maxFills')).toHaveCount(0);
});

test('the amount slider on a pair: a sell is a share of the EXKCC balance, a buy a share of what the EXUSD balance buys', async ({ appPage: page, mock }) => {
  await openPair(page, mock, { usd: 10n });
  const amount = page.getByTestId('order-amount');
  const range = page.getByTestId('order-amount-range');
  await pickType(page, 'limit', 'sell');
  await fillFields(page, { price: '0.0515' });
  await expect(range).toBeEnabled();
  const held = await balanceOf(mock, 'EXKCC');
  await page.getByTestId('order-amount-pct-100').click();
  await expect.poll(async () => BigInt(Math.round(Number(await amount.inputValue()) * 1e8))).toBe(held);
  await page.getByTestId('order-amount-pct-50').click();
  await expect.poll(async () => BigInt(Math.round(Number(await amount.inputValue()) * 1e8))).toBe(held / 2n);
  // A buy pays EXUSD: 100 % is what Max gives.
  await page.getByTestId('order-side-buy').click();
  await fillFields(page, { price: '0.049' });
  await expect(range).toBeEnabled();
  await page.getByTestId('order-available').click();
  await expect(amount).not.toHaveValue('');
  const max = await amount.inputValue();
  await page.getByTestId('order-amount-pct-0').click();
  await expect(amount).toHaveValue('');
  await page.getByTestId('order-amount-pct-100').click();
  await expect(amount).toHaveValue(max);
});

test('without the pair routes the view says "pair book unavailable" and still plans pair orders', async ({ appPage: page, mock }) => {
  await page.route('**/v1/pairs/**', (route) => route.fulfill({ status: 404, contentType: 'application/json', headers: { 'access-control-allow-origin': '*' }, body: '{"error":{"code":"not_found","message":"no such route"}}' }));
  await openPair(page, mock);
  await expect(page.getByTestId('pair-book-unavailable')).toBeVisible();
  await pickType(page, 'limit', 'buy');
  await fillFields(page, { price: '0.049', amount: '1' });
  // Buying EXKCC pays EXUSD: alice holds none, so the planner reports the shortfall in EXUSD (the
  // ticket still works without the pair book).
  await expect(page.getByTestId('order-issue-PAIR_INSUFFICIENT_TOKENS')).toBeVisible({ timeout: 15_000 });
  await expect(page.getByTestId('order-issue-PAIR_INSUFFICIENT_TOKENS')).toContainText('Not enough EXUSD');
  await expect(page.getByTestId('order-place')).toBeDisabled();
});

test('picking a quote token keeps the layout: the chart stays in the same place and size, the book and the ticket keep their areas', async ({ appPage: page, mock }) => {
  await mock.seed({ pair: true });
  await fund(mock, 'alice');
  await listPair(page);
  const base = (await mock.token()).covenant_id;
  await page.goto(`/#/market/${base}`);
  await connectWallet(page);
  await expect(page.getByTestId('chart-section')).toBeVisible();
  await expect(page.getByTestId('price-chart')).toBeVisible();
  const before = (await page.getByTestId('chart-section').boundingBox())!;
  const beforeBox = (await page.getByTestId('price-chart').locator('.chart-box').boundingBox())!;
  await pickAsset(page, 'market-quote-select', QUOTE);
  await expect(page).toHaveURL(new RegExp(`#/market/${base}/${QUOTE}$`));
  await expect(page.getByTestId('chart-section')).toBeVisible();
  await expect(page.getByTestId('price-chart')).toBeVisible();
  const after = (await page.getByTestId('chart-section').boundingBox())!;
  const afterBox = (await page.getByTestId('price-chart').locator('.chart-box').boundingBox())!;
  // The pair's chart panel can have a note under the chart (a leg that has not traded for a day):
  // its box is the token's less it, the panel the same row.
  expect(beforeBox.height - afterBox.height, 'the pair chart is the token chart less its notes').toBeGreaterThanOrEqual(0);
  expect(beforeBox.height - afterBox.height).toBeLessThan(48);
  expect(Math.abs(after.width - before.width)).toBeLessThan(2);
  expect(Math.abs(after.x - before.x)).toBeLessThan(2);
  // The book and the ticket keep their areas: book left of the chart, ticket right of it (three
  // columns on a wide screen).
  const book = (await page.getByTestId('pair-book-section').boundingBox())!;
  const ticket = (await page.getByTestId('order-ticket').boundingBox())!;
  expect(book.x + book.width).toBeLessThanOrEqual(after.x + 1);
  expect(ticket.x).toBeGreaterThanOrEqual(after.x + after.width - 1);
  // The pair chart is derived from the two KAS markets, in the pair's unit.
  await expect(page.getByTestId('chart-unit')).toHaveText('EXUSD per EXKCC');
  // its note is behind the chart title's "?"
  await page.getByTestId('pair-chart-note').click();
  await expect(page.getByTestId('pair-chart-note-panel')).toContainText('pair fills count only as volume');
  await page.keyboard.press('Escape');
  await expect(page.getByTestId('price-chart')).toHaveAttribute('data-state', /^(ready|empty)$/);
});

test('a pair buy chooses what happens to the bought tokens: Each fill by default, Collected (one carrier), no "Added to one UTXO"', async ({ appPage: page, mock }) => {
  await page.setViewportSize({ width: 1280, height: 1000 });
  await openPair(page, mock, { usd: 10n });
  await pickType(page, 'limit', 'buy');
  await fillFields(page, { price: '0.048', amount: '2', minFill: '0.5' });
  const box = page.getByTestId('order-advanced');
  if ((await box.getAttribute('open')) === null) await box.locator('summary').click();
  const select = page.getByTestId('field-delivery');
  await expect(select).toHaveAttribute('data-value', 'each');
  expect(await optionValues(select)).toEqual(['each', 'collected']);
  await expect(page.getByTestId('order-delivery-note')).toHaveText('Every fill arrives in your wallet as its own UTXO.');
  await expect(page.getByTestId('field-maxFills')).toBeVisible();
  await waitReviewable(page);
  const shots = process.env.KOB_DELIVERY_SHOTS;
  if (shots) {
    await page.getByTestId('order-delivery-note').scrollIntoViewIfNeeded();
    await page.getByTestId('order-ticket').screenshot({ path: `${shots}/delivery-pair-advanced.png` });
  }
  const placed = await placeOrderAndRead(page, mock);
  expect(placed.views[0].contract).toBe('KobPair');
  expect(placed.views[0].state.state).toMatchObject({ side: '2', mode: '0', bought: '0' });
  // Collected: the Fills box goes.
  await fillFields(page, { delivery: 'collected' });
  await expect(page.getByTestId('field-maxFills')).toHaveCount(0);
  await expect(page.getByTestId('order-delivery-note')).toHaveText('Fills collect in the order and arrive as one UTXO when it ends.');
});

test('a pair sell receives EXUSD: Each fill by default, the hint names EXUSD, no "Added to one UTXO"', async ({ appPage: page, mock }) => {
  await page.setViewportSize({ width: 1280, height: 1000 });
  await openPair(page, mock);
  await pickType(page, 'limit', 'sell');
  await fillFields(page, { price: '0.0515', amount: '2', minFill: '0.5' });
  const box = page.getByTestId('order-advanced');
  if ((await box.getAttribute('open')) === null) await box.locator('summary').click();
  const select = page.getByTestId('field-delivery');
  await expect(select).toHaveAttribute('data-value', 'each');
  expect(await optionValues(select)).toEqual(['each', 'collected']);
  await expect(page.getByTestId('order-delivery-note')).toHaveText('Every fill of EXUSD arrives in your wallet as its own UTXO.');
  await expect(page.getByTestId('field-maxFills')).toBeVisible();
  await waitReviewable(page);
  const shots = process.env.KOB_DELIVERY_SHOTS;
  if (shots) {
    await page.getByTestId('order-delivery-note').scrollIntoViewIfNeeded();
    await page.getByTestId('order-ticket').screenshot({ path: `${shots}/delivery-pair-sell-advanced.png` });
  }
  const placed = await placeOrderAndRead(page, mock);
  expect(placed.views[0].contract).toBe('KobPair');
  expect(placed.views[0].state.state).toMatchObject({ side: '1', mode: '0', bought: '0' });
  // Collected: one carrier, the hint says so.
  await fillFields(page, { delivery: 'collected' });
  await expect(page.getByTestId('order-delivery-note')).toHaveText('Fills of EXUSD collect in the order and arrive as one UTXO when it ends.');
  await expect(page.getByTestId('field-maxFills')).toHaveCount(0);
  // An IOC sell delivers at each fill: no row.
  await pickType(page, 'ioc', 'sell');
  await expect(page.getByTestId('field-delivery')).toHaveCount(0);
});
