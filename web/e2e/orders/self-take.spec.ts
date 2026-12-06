// A crossing order fills directly from the wallet (kob/take.ts): the user is the taker of the
// resting orders, at their prices, with no executor, and pays only the network fee. The default
// book (mock/seed.mjs) is the market maker's: asks of 3 and 4 EXKCC at 0.0251, then 10 at 0.0252;
// bids of 4 and 5 at 0.0249. Every take is a real transaction the mock node validates in the script
// engine.
import { mkdirSync } from 'node:fs';
import { expect, test, type MockClient } from '../fixtures';
import { TOKEN, fund, gotoOrders, openMarket } from '../helpers/env';
import { clickPlace, clickPlaceOnly, confirmReceipt, confirmUntil, fillFields, pickType, placedBy, readReceipt, cancelReceipt, settlePlan, waitReviewable, waitSubmitted } from '../helpers/ticket';

test.use({ autoOpen: false });

const SHOTS = process.env.KOB_TAKE_SHOTS ?? '';
/** Screenshots of the direct fills in the Portfolio tables and the Activity log, when set. */
const HISTORY_SHOTS = process.env.KOB_TAKE_HISTORY_SHOTS ?? '';

/** The market page's orders panel on one of its tabs (This market). */
async function ordersTab(page: import('@playwright/test').Page, tab: 'fills' | 'history'): Promise<import('@playwright/test').Locator> {
  const panel = page.getByTestId('market-orders');
  await panel.scrollIntoViewIfNeeded();
  await panel.getByTestId(tab === 'fills' ? 'orders-tab-fills' : 'orders-tab-history').click();
  return panel;
}

/**
 * alice's funded balance of the default token, base units (the funding first: it may land a moment
 * after `fund`)
 */
async function tokensOf(mock: MockClient): Promise<bigint> {
  await expect.poll(() => tokensNow(mock)).toBeGreaterThan(0n);
  return tokensNow(mock);
}
async function tokensNow(mock: MockClient): Promise<bigint> {
  const tok = await mock.token();
  const b = await mock.balance('alice');
  return BigInt(b.tokens[tok.ticker] ?? '0');
}
const activeOf = async (mock: MockClient) => (await mock.ordersOf('alice')).filter((o) => o.status === 'open' || o.status === 'partial');

/** The ticket says it fills from the book, with the amount and the rest. */
async function expectTake(page: import('@playwright/test').Page, fills: RegExp, rest?: RegExp): Promise<void> {
  await settlePlan(page);
  await expect(page.getByTestId('order-take')).toBeVisible();
  await expect(page.getByTestId('order-take-fills')).toHaveText(fills);
  await expectOneRow(page);
  if (rest) await expect(page.getByTestId('order-take-rest')).toHaveText(rest);
  else await expect(page.getByTestId('order-take-rest')).toHaveCount(0);
}

/**
 * What the user sees of the block, whatever the font: each line one row (a narrow ticket cuts its
 * end, the fee first), its whole text in its tooltip, and no sideways scroll of the page.
 */
async function expectOneRow(page: import('@playwright/test').Page): Promise<void> {
  for (const id of ['order-take-fills', 'order-take-rest']) {
    const el = page.getByTestId(id);
    if ((await el.count()) === 0) continue;
    const r = await el.evaluate((e) => {
      const cs = getComputedStyle(e);
      const line = parseFloat(cs.lineHeight) || parseFloat(cs.fontSize) * 1.3;
      return { height: e.getBoundingClientRect().height, line, title: e.getAttribute('title') ?? '', text: (e.textContent ?? '').trim() };
    });
    expect(r.height, `${id}: one row`).toBeLessThanOrEqual(r.line * 1.5);
    expect(r.title.trim(), `${id}: the whole line is its tooltip`).toBe(r.text);
  }
  expect(await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth), 'no sideways scroll').toBeLessThanOrEqual(0);
}

test.describe('a wide fallback font (CI renders with other fonts)', () => {
  for (const [name, viewport] of [['desktop', { width: 1280, height: 800 }], ['phone', { width: 390, height: 844 }]] as const) {
    test(`${name}: the lines stay one row each, the fee cut first`, async ({ appPage: page, mock }) => {
      await page.setViewportSize(viewport);
      await fund(mock);
      await openMarket(page, mock);
      await page.addStyleTag({ content: '* { font-family: Verdana, "DejaVu Sans", sans-serif !important; letter-spacing: 0.02em !important; }' });
      await pickType(page, 'limit', 'buy');
      await fillFields(page, { amount: '10', price: '0.0251' });
      await expectTake(page, /^Fills now: 7 EXKCC at 0\.0251 avg/, /^Rest: 3 EXKCC at 0\.0251$/);
      await expect(page.getByTestId('order-take-fills')).toHaveAttribute('title', /^Fills now: 7 EXKCC at 0\.0251 avg · fee ~0\.0\d\d? KAS$/);
    });
  }
});

test.describe('direct fill from the book', () => {
  test('a crossing limit buy fills now from the asks at their price, no order is placed', async ({ appPage: page, mock, wallet }) => {
    await fund(mock);
    await openMarket(page, mock);
    const before = await tokensOf(mock);
    await pickType(page, 'limit', 'buy');
    // 0.0001 KAS above the best ask
    await fillFields(page, { amount: '2', price: '0.0252' });
    await expectTake(page, /^Fills now: 2 EXKCC at 0\.0251 avg · fee ~0\.0\d+ KAS$/);
    await clickPlaceOnly(page);
    // the final confirmation: what it fills and at what price, the fee
    const r = await readReceipt(page);
    expect(r.title).toBe('Fill from the book');
    expect(r.lines['Fills from the book']).toBe('2 EXKCC from 1 order(s)');
    expect(r.lines['Fill price']).toBe('0.0251 KAS per EXKCC (average)');
    expect(r.problems).toBe(false);
    if (SHOTS) {
      mkdirSync(SHOTS, { recursive: true });
      await page.screenshot({ path: `${SHOTS}/desktop-confirm.png` });
    }
    await page.getByTestId('confirm-order-ok').click();
    const txid = await waitSubmitted(page);
    const placed = await placedBy(mock, txid);
    expect(placed.submission.created).toEqual([]);
    expect(await tokensOf(mock)).toBe(before + 2n * TOKEN);
    expect(await activeOf(mock)).toEqual([]);
    expect((await wallet!.calls()).length).toBe(1);
    // the direct fill is the wallet's own trade: a line of Trade history, and a row of Order history
    const fills = await ordersTab(page, 'fills');
    const line = fills.locator(`[data-testid=wallet-fill-row][data-txid="${txid}"]`);
    await expect(line).toHaveAttribute('data-take', '1');
    await expect(line.getByTestId('wallet-fill-take')).toContainText('Fill from the book');
    await expect(line.getByTestId('wallet-fill-side')).toContainText('Buy');
    await expect(fills.getByTestId('orders-tab-fills')).toContainText(/(d+)/);
    if (HISTORY_SHOTS) {
      mkdirSync(HISTORY_SHOTS, { recursive: true });
      await page.evaluate(() => document.documentElement.setAttribute('data-theme', 'dark'));
      await fills.screenshot({ path: `${HISTORY_SHOTS}/2-trade-history-take.png` });
    }
    const history = await ordersTab(page, 'history');
    await expect(history.getByTestId(`take-row-${txid}`)).toHaveAttribute('data-status', /^(filled|pending)$/);
    // the market's Activity log: Mine only keeps the take's row, marked as the wallet's
    const log = page.getByTestId('activity');
    await log.scrollIntoViewIfNeeded();
    await page.getByTestId('activity-mine').click();
    await expect(page.getByTestId('activity-mine')).toHaveAttribute('aria-pressed', 'true');
    await expect(log.locator(`[data-testid=activity-row][data-txid="${txid}"]`)).toHaveAttribute('data-mine', '1', { timeout: 30_000 });
    if (HISTORY_SHOTS) await log.screenshot({ path: `${HISTORY_SHOTS}/2-activity-mine-only.png` });
    // a take known only to the indexer (this browser's take store wiped): Trade history shows it
    // from the fills the wallet paid for (`/v1/fills?payer=`)
    await page.evaluate(() => {
      for (const k of Object.keys(localStorage)) if (k.startsWith('kob.takes.v1:')) localStorage.removeItem(k);
    });
    await gotoOrders(page, 'fills');
    const portfolio = page.getByTestId('orders-view');
    await expect(portfolio.locator(`[data-testid=wallet-fill-row][data-txid="${txid}"]`)).toHaveAttribute('data-take', '1', { timeout: 20_000 });
    await expect(portfolio.locator(`[data-testid=wallet-fill-row][data-txid="${txid}"]`)).toHaveAttribute('data-pending', '0');
  });

  test('a partial cross: the crossing asks are taken, the rest rests at the limit in the same flow', async ({ appPage: page, mock, wallet }) => {
    await fund(mock);
    await openMarket(page, mock);
    const before = await tokensOf(mock);
    await pickType(page, 'limit', 'buy');
    await fillFields(page, { amount: '10', price: '0.0251' });
    await expectTake(page, /^Fills now: 7 EXKCC at 0\.0251 avg · fee ~0\.0\d+ KAS$/, /^Rest: 3 EXKCC at 0\.0251$/);
    await clickPlaceOnly(page);
    await confirmUntil(page, page.getByTestId('order-take-step-rest').and(page.locator('[data-state="done"]')));
    await expect(page.getByTestId('order-take-stepper')).toBeVisible();
    await expect(page.getByTestId('order-take-step-1')).toHaveAttribute('data-state', 'done');
    await waitSubmitted(page);
    expect(await tokensOf(mock)).toBe(before + 7n * TOKEN);
    const rest = await activeOf(mock);
    expect(rest).toHaveLength(1);
    expect([2, 'bid', 'buy']).toContain(rest[0].side); // the indexer's side code of a bid
    expect(String(rest[0].price)).toBe('2510000');
    // one signature per transaction: the take, then the rest
    expect((await wallet!.calls()).length).toBe(2);
  });

  test('a partial take of an ask: it stays in the book with what it has left; the "Fills now" line goes with the amount', async ({ appPage: page, mock }) => {
    await fund(mock);
    await openMarket(page, mock);
    const tok = await mock.token();
    const ask = (await mock.orders(`token=${tok.covenant_id}&status=active&limit=200`)).find((o) => o.side === 1 && String(o.price) === '2520000')!;
    expect(ask.amount_left).toBe((10n * TOKEN).toString());
    await pickType(page, 'limit', 'buy');
    // 3 + 4 at 0.0251, then 3 of the 10 at 0.0252
    await fillFields(page, { amount: '10', price: '0.0252' });
    await expectTake(page, /^Fills now: 10 EXKCC at 0\.0251\d* avg/);
    await clickPlaceOnly(page);
    const stepper = page.getByTestId('order-take-stepper');
    await confirmUntil(page, stepper.filter({ hasNot: page.locator('[data-state="waiting"], [data-state="current"]') }));
    await waitSubmitted(page);
    const after = await mock.order(ask.covenant_id);
    expect(after.status).toBe('partial');
    expect(after.state_known).toBe(true);
    expect(after.amount_left).toBe((7n * TOKEN).toString());
    expect(after.state.state.amountLeft).toBe((7n * TOKEN).toString());
    // the book: the ask at 0.0252 with its 7 left, the asks at 0.0251 gone
    const book = page.getByTestId('order-book');
    await expect(book.locator(`[data-testid=book-ask-row][data-amount="${7n * TOKEN}"]`, { hasText: /^0\.0252/ })).toHaveCount(1, { timeout: 15_000 });
    await expect(book.locator('[data-testid=book-ask-row]', { hasText: /^0\.0251/ })).toHaveCount(0);
    // the amount resets: what the click filled is not offered as "Fills now"; the steps stay
    await expect(page.getByTestId('order-amount')).toHaveValue('');
    await expect(page.getByTestId('order-take-fills')).toHaveCount(0);
    await expect(stepper).toBeVisible();
    // a new amount: the line is the new plan's, on the book as it is now
    await fillFields(page, { amount: '2', price: '0.0252' });
    await expectTake(page, /^Fills now: 2 EXKCC at 0\.0252 avg/);
  });

  test('a lost race: the taken order is gone at the node, the book is read again and the take is tried once more', async ({ appPage: page, mock, wallet }) => {
    await fund(mock);
    await openMarket(page, mock);
    const before = await tokensOf(mock);
    await pickType(page, 'limit', 'buy');
    await fillFields(page, { amount: '2', price: '0.0252' });
    await expectTake(page, /^Fills now: 2 EXKCC at 0\.0251 avg/);
    // the node refuses the first take as if its ask had been spent by someone else
    await mock.failNextSubmit('transaction has an orphan input: already spent by another transaction', 1);
    await clickPlaceOnly(page);
    await confirmUntil(page, page.getByTestId('order-take-step-1').and(page.locator('[data-state="done"]')));
    await waitSubmitted(page);
    expect(await tokensOf(mock)).toBe(before + 2n * TOKEN);
    expect(await activeOf(mock)).toEqual([]);
    expect((await wallet!.calls()).length).toBe(2);
    // The retry is planned again on a fresh book and clock. Its lock time follows the node's DAA, so
    // it is the same transaction when the DAA did not move (one attempt, which filled) and another
    // one when it did (two attempts: the first not filled, the race lost, the second filled).
    // Either way exactly one attempt filled, and any other is not filled with the race as its reason.
    const history = await ordersTab(page, 'history');
    const takes = history.locator('[data-type=take]');
    await expect(takes.and(page.locator('[data-status=filled], [data-status=pending]'))).toHaveCount(1);
    const n = await takes.count();
    expect([1, 2]).toContain(n);
    const lost = takes.and(page.locator('[data-status=not-filled]'));
    await expect(lost).toHaveCount(n - 1);
    if (n === 2) await expect(lost.locator('[data-testid^=take-reason-]')).toHaveText('Not filled: the order was taken first');
  });

  test('a take that loses the race twice: Order history keeps the attempt as not filled, with why; Trade history has none', async ({ appPage: page, mock }) => {
    await fund(mock);
    await openMarket(page, mock);
    await pickType(page, 'limit', 'buy');
    await fillFields(page, { amount: '2', price: '0.0252' });
    await expectTake(page, /^Fills now: 2 EXKCC at 0.0251 avg/);
    await mock.failNextSubmit('transaction has an orphan input: already spent by another transaction', 2);
    await clickPlaceOnly(page);
    // the second loss places the order on the book instead
    await confirmUntil(page, page.getByTestId('order-take-stepper').filter({ hasNot: page.locator('[data-state="waiting"], [data-state="current"]') }));
    // The second try is planned again on a fresh book and clock, so it is the same transaction when the
    // node's DAA did not move (one attempt) and another one when it did (two attempts). Either way no
    // attempt filled, and every attempt is not filled with the race as its reason.
    const history = await ordersTab(page, 'history');
    const takes = history.locator('[data-type=take]');
    const lost = takes.and(page.locator('[data-status=not-filled]'));
    await expect(lost.first()).toBeVisible();
    const n = await takes.count();
    expect([1, 2]).toContain(n);
    await expect(lost).toHaveCount(n);
    for (let i = 0; i < n; i++) {
      const row = lost.nth(i);
      await expect(row.locator('[data-testid^=take-reason-]')).toHaveText('Not filled: the order was taken first');
      await expect(row.getByText('Not filled', { exact: true })).toBeVisible();
      await expect(row.locator('[data-testid^=order-cancel-]')).toHaveCount(0);
    }
    await expect(history.getByTestId('orders-tab-history')).toContainText(/\(\d+\)/);
    if (HISTORY_SHOTS) {
      mkdirSync(HISTORY_SHOTS, { recursive: true });
      await page.evaluate(() => document.documentElement.setAttribute('data-theme', 'dark'));
      await history.screenshot({ path: `${HISTORY_SHOTS}/2-order-history-take-not-filled.png` });
    }
    const fills = await ordersTab(page, 'fills');
    await expect(fills.locator('[data-testid=wallet-fill-row][data-take="1"]')).toHaveCount(0);
  });

  test('a crossing limit sell fills now into the bids', async ({ appPage: page, mock }) => {
    await fund(mock);
    await openMarket(page, mock);
    const before = await tokensOf(mock);
    const kas0 = BigInt((await mock.balance('alice')).kas);
    await pickType(page, 'limit', 'sell');
    // the whole first bid (a part of it would leave its rest as dust: KIP-9)
    await fillFields(page, { amount: '4', price: '0.0248' });
    await expectTake(page, /^Fills now: 4 EXKCC at 0\.0249 avg · fee ~0\.0\d+ KAS$/);
    await clickPlace(page);
    await waitSubmitted(page);
    expect(await tokensOf(mock)).toBe(before - 4n * TOKEN);
    // 4 x 0.0249 KAS less the fee (and the KAS the token change does not carry)
    const kas1 = BigInt((await mock.balance('alice')).kas);
    expect(kas1 - kas0).toBeGreaterThan(9_000_000n);
    expect(await activeOf(mock)).toEqual([]);
  });

  test('the auction stays one choice away', async ({ appPage: page, mock }) => {
    await fund(mock);
    await openMarket(page, mock);
    await pickType(page, 'limit', 'buy');
    await fillFields(page, { amount: '2', price: '0.0252', crossing: 'auction' });
    await settlePlan(page);
    await expect(page.getByTestId('order-take')).toHaveCount(0);
    await clickPlace(page);
    await waitSubmitted(page);
    expect(await activeOf(mock)).toHaveLength(1);
  });
});

test.describe('direct fill by time in force', () => {
  test('market and IOC go to the executors by default; the direct fill is one choice away', async ({ appPage: page, mock }) => {
    await fund(mock);
    await openMarket(page, mock);
    for (const type of ['market', 'ioc'] as const) {
      await pickType(page, type, 'buy');
      await fillFields(page, type === 'market' ? { amount: '2' } : { amount: '2', price: '0.0252' });
      await settlePlan(page);
      await expect(page.getByTestId('order-take')).toHaveCount(0);
      await fillFields(page, { direct: 'take' });
      await settlePlan(page);
      await expect(page.getByTestId('order-take')).toBeVisible();
    }
    // a FOK fills from the book by default
    await pickType(page, 'fok', 'buy');
    await fillFields(page, { amount: '2', price: '0.0252' });
    await expectTake(page, /^Fills now: 2 EXKCC at 0.0251 avg/);
  });


  test('market buy filled now: takes the asks within its worst price, nothing else is placed', async ({ appPage: page, mock }) => {
    await fund(mock);
    await openMarket(page, mock);
    const before = await tokensOf(mock);
    await pickType(page, 'market', 'buy');
    await fillFields(page, { amount: '5', direct: 'take' });
    await expectTake(page, /^Fills now: 5 EXKCC at 0\.0251 avg · fee ~0\.0\d+ KAS$/);
    await clickPlace(page);
    await waitSubmitted(page);
    expect(await tokensOf(mock)).toBe(before + 5n * TOKEN);
    expect(await activeOf(mock)).toEqual([]);
  });

  test('market buy filled now: a later take stops at the worst price shown, however the book moved', async ({ appPage: page, mock, wallet }) => {
    await fund(mock);
    // bob's ask at ten times the best price, beyond the worst price the market order allows
    await mock.post('/mock/place', { key: 'bob', side: 'ask', price: '25100000', amount: (5n * TOKEN).toString() });
    await openMarket(page, mock);
    const before = await tokensOf(mock);
    await pickType(page, 'market', 'buy');
    // more than the asks within the worst price: more than one transaction of takes, and a rest
    await fillFields(page, { amount: '70', direct: 'take' });
    await expectTake(page, /^Fills now: 62 EXKCC at 0\.025\d+ avg/, /^Rest: not placed$/);
    await waitReviewable(page);
    // Once the first take is in, someone takes the maker's asks that are left: bob's ask is the
    // touch.
    const sent0 = (await mock.submitted(false)).length;
    let swept = false;
    await page.route('**/v1/books/**', async (route) => {
      if (!swept && (await mock.submitted(false)).length > sent0) {
        swept = true;
        for (const a of (await mock.ordersOf('maker')).filter((o) => [1, 'ask', 'sell'].includes(o.side))) {
          await mock.post('/mock/take', { covenant_id: a.covenant_id, amount: a.amount_left });
        }
      }
      await route.continue();
    });
    await page.getByTestId('order-place').click();
    await readReceipt(page);
    await confirmReceipt(page);
    await expect(page.getByTestId('order-take-step-1')).toHaveAttribute('data-state', 'done', { timeout: 30_000 });
    // The next take would pay bob's price: the run stops and says how much was filled.
    const popup = page.getByTestId('confirm-order');
    const toast = page.getByTestId('toast-error');
    await popup.or(toast).first().waitFor({ state: 'visible', timeout: 30_000 });
    if (process.env.KOB_WM1_SHOT) await page.screenshot({ path: process.env.KOB_WM1_SHOT });
    expect(swept).toBe(true);
    await expect(popup).toHaveCount(0);
    // "sent", not "filled": the fills count once a block holds them
    await expect(toast).toContainText(/^Fill from the book stopped: Sent fills of \d+ EXKCC \(they count once a block holds them\)\. The next fill would pass the worst price shown \(0\.0258\d*\), so the rest is not placed\./);
    const filled = BigInt(/Sent fills of (\d+) EXKCC/.exec((await toast.textContent()) ?? '')![1]!);
    await expect(page.getByTestId('order-take-step-2')).toHaveAttribute('data-state', 'failed');
    expect(await wallet!.calls()).toHaveLength(1);
    await expect.poll(() => tokensNow(mock)).toBe(before + filled * TOKEN);
    expect((await mock.ordersOf('bob')).filter((o) => o.status === 'open')).toHaveLength(1);
  });

  test('market sell filled now: takes the bids within its worst price', async ({ appPage: page, mock }) => {
    await fund(mock);
    await openMarket(page, mock);
    const before = await tokensOf(mock);
    await pickType(page, 'market', 'sell');
    await fillFields(page, { amount: '9', direct: 'take' });
    await expectTake(page, /^Fills now: 9 EXKCC at 0\.0249 avg · fee ~0\.0\d+ KAS$/);
    await clickPlace(page);
    await waitSubmitted(page);
    expect(await tokensOf(mock)).toBe(before - 9n * TOKEN);
    expect(await activeOf(mock)).toEqual([]);
  });

  test('IOC filled now: takes what crosses, the rest is not placed', async ({ appPage: page, mock }) => {
    await fund(mock);
    await openMarket(page, mock);
    const before = await tokensOf(mock);
    await pickType(page, 'ioc', 'buy');
    await fillFields(page, { amount: '10', price: '0.0251', direct: 'take' });
    await expectTake(page, /^Fills now: 7 EXKCC at 0\.0251 avg/, /^Rest: not placed$/);
    await clickPlace(page);
    await waitSubmitted(page);
    expect(await tokensOf(mock)).toBe(before + 7n * TOKEN);
    expect(await activeOf(mock)).toEqual([]);
  });

  test('FOK: all in one transaction, or refused before signing', async ({ appPage: page, mock }) => {
    await fund(mock);
    await openMarket(page, mock);
    const before = await tokensOf(mock);
    await pickType(page, 'fok', 'buy');
    await fillFields(page, { amount: '10', price: '0.0251' });
    await settlePlan(page);
    await expect(page.getByTestId('order-issue-TAKE_FOK_UNFILLED')).toBeVisible();
    await expect(page.getByTestId('order-place')).toBeDisabled();
    await fillFields(page, { amount: '7' });
    await expectTake(page, /^Fills now: 7 EXKCC at 0\.0251 avg · fee ~0\.0\d+ KAS$/);
    await clickPlace(page);
    await waitSubmitted(page);
    expect(await tokensOf(mock)).toBe(before + 7n * TOKEN);
  });
});

test.describe('executor tip', () => {
  test('the toggle sets the tip from the measured match fee; a tip typed by hand turns it off', async ({ appPage: page, mock }) => {
    await fund(mock);
    await openMarket(page, mock);
    await pickType(page, 'limit', 'buy');
    await fillFields(page, { amount: '20', price: '0.024', tipAuto: true });
    const tip = page.getByTestId('order-tip');
    await expect(tip).not.toHaveValue('');
    await expect(page.getByTestId('field-tipAuto-total')).toHaveText(/^Tip in all: 0\.0\d+ KAS$/);
    // the caveat is field help: hidden until the ticket's "?" shows the help
    await expect(page.getByTestId('field-tipAuto-partial')).toBeHidden();
    await page.getByTestId('order-help-toggle').click();
    await expect(page.getByTestId('field-tipAuto-partial')).toBeVisible();
    await expect(page.getByTestId('field-tipAuto-partial')).toHaveText('Covers one fill of the whole order; small partial fills may wait.');
    await page.getByTestId('order-help-toggle').click();
    const v = Number(await tip.inputValue());
    expect(v).toBeGreaterThan(0);
    // over the whole 20 EXKCC: the tip in all is about 1.25 x one match fee, never many fees
    const total = Number((await page.getByTestId('field-tipAuto-total').textContent())!.replace(/[^\d.]/g, ''));
    expect(total).toBeLessThan(0.1);
    expect(v * 20).toBeCloseTo(total, 6);
    await waitReviewable(page);
    // a hand-typed tip is the user's own
    await fillFields(page, { tip: '0.0001' });
    await expect(page.getByTestId('field-tipAuto')).not.toBeChecked();
    await expect(tip).toHaveValue('0.0001');
    await expect(page.getByTestId('field-tipAuto-total')).toHaveCount(0);
  });
});

test.describe('screenshots of the ticket before signing', () => {
  test.skip(!SHOTS, 'KOB_TAKE_SHOTS names the folder');
  test('desktop light', async ({ appPage: page, mock }) => {
    await page.emulateMedia({ colorScheme: 'light' });
    await fund(mock);
    await openMarket(page, mock);
    await pickType(page, 'limit', 'buy');
    await fillFields(page, { amount: '10', price: '0.0251' });
    await expectTake(page, /^Fills now: 7 EXKCC/, /^Rest: 3 EXKCC at 0\.0251$/);
    // the block is at the end of the ticket's scrolling form
    await page.getByTestId('order-take').scrollIntoViewIfNeeded();
    mkdirSync(SHOTS, { recursive: true });
    await page.getByTestId('order-ticket').screenshot({ path: `${SHOTS}/desktop-ticket.png` });
  });
  test.describe('phone', () => {
    test.use({ viewport: { width: 390, height: 844 } });
    test('phone', async ({ appPage: page, mock }) => {
      await page.emulateMedia({ colorScheme: 'light' });
      await fund(mock);
      await openMarket(page, mock);
      await pickType(page, 'limit', 'buy');
      await fillFields(page, { amount: '10', price: '0.0251' });
      await expectTake(page, /^Fills now: 7 EXKCC/, /^Rest: 3 EXKCC at 0\.0251$/);
      await page.getByTestId('order-take').evaluate((el) => el.scrollIntoView({ block: 'center' }));
      mkdirSync(SHOTS, { recursive: true });
      await page.screenshot({ path: `${SHOTS}/phone-ticket.png` });
      await clickPlaceOnly(page);
      await readReceipt(page);
      await page.screenshot({ path: `${SHOTS}/phone-confirm.png` });
      await cancelReceipt(page);
    });
  });
});
