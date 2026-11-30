// One market page: the title bar shows `BASE / QUOTE` with a drop-down on each side (KAS and the
// tokens). Choosing the other asset changes the market in place (same layout, URL follows, back
// works). And the flip is complete: everything on the page follows the displayed orientation.
import { readFileSync } from 'node:fs';
import type { Page } from '@playwright/test';
import { expect, test } from '../fixtures';
import { TESTID } from '../testids';
import { connectWallet, fund, listExkcc, pickAsset, pickerValues } from '../helpers/env';
import { chooseOption, optionLabel, optionLabels } from '../helpers/dropdown';
import { fillFields } from '../helpers/ticket';

test.use({ autoOpen: false });

const QUOTE = 'e7'.repeat(32);

/**
 * The example registry with EXKCC listed and EXUSD (6 decimals) as a second listed token, matching
 * the mock pair seed.
 */
async function listBoth(page: Page): Promise<void> {
  const reg = JSON.parse(readFileSync(new URL('../../../registry/tokens.example.json', import.meta.url), 'utf8'));
  for (const t of reg.templates) t.review_status = 'reviewed';
  const exkcc = reg.tokens.find((t: { ticker: string }) => t.ticker === 'EXKCC');
  exkcc.verified = true;
  reg.tokens.push({ ...exkcc, ticker: 'EXUSD', name: 'Example USD (fictional)', covenant_id: QUOTE, decimals: 6, display: { description: 'Fictional quote token of the e2e mock.' } });
  await page.route('**/registry/tokens.json', (route) =>
    route.fulfill({ status: 200, contentType: 'application/json', headers: { 'access-control-allow-origin': '*' }, body: JSON.stringify(reg) }),
  );
}

const box = async (page: Page, id: string) => (await page.getByTestId(id).boundingBox())!;
const pairOf = (page: Page) => page.getByTestId('market-pair');
const num = (s: string | null | undefined): number => Number((s ?? '').replace(/[,%+\s]/g, ''));

test.describe('one market page, a pair selector', () => {
  test('there is no "Trade against" control; BASE / QUOTE is the title and the quote selector lists KAS and the other tokens', async ({ appPage: page, mock }) => {
    await mock.seed({ pair: true });
    await listBoth(page);
    const base = (await mock.token()).covenant_id;
    await page.goto(`/#/market/${base}`);
    await expect(pairOf(page)).toHaveAttribute('data-pair', 'EXKCC/KAS');
    await expect(page.getByText('Trade against')).toHaveCount(0);
    await expect(page.getByText('Choose a quote token...')).toHaveCount(0);
    await expect(page.getByTestId('pair-quote-select')).toHaveCount(0);
    const quote = page.getByTestId('market-quote-select');
    await expect(quote).toHaveAttribute('data-value', 'kas');
    const values = await pickerValues(page, 'market-quote-select');
    expect(values[0]).toBe('kas');
    expect(values).toContain(QUOTE);
    expect(values).not.toContain(base);
    // The base side lists the tokens (never the quote).
    const baseValues = await pickerValues(page, 'market-base-select');
    expect(baseValues).toContain(base);
    expect(baseValues).toContain(QUOTE);
    expect(baseValues).not.toContain('kas');
  });

  test('choosing a quote changes the market in place: same layout, the URL follows, back and forward work, both ways round', async ({ appPage: page, mock }) => {
    await mock.seed({ pair: true });
    await fund(mock, 'alice');
    await listBoth(page);
    const base = (await mock.token()).covenant_id;
    await page.goto(`/#/market/${base}`);
    await connectWallet(page);
    await expect(page.getByTestId('price-chart')).toBeVisible();
    const chart0 = await box(page, 'chart-section');
    const book0 = await box(page, 'book-section');
    const ticket0 = await box(page, 'order-ticket');
    const title0 = await box(page, 'market-pair');
    const stats0 = await box(page, 'market-stats');

    await pickAsset(page, 'market-quote-select', QUOTE);
    await expect(page).toHaveURL(new RegExp(`#/market/${base}/${QUOTE}$`));
    await expect(pairOf(page)).toHaveAttribute('data-pair', 'EXKCC/EXUSD');
    await expect(page.getByTestId('pair-book')).toBeVisible();
    // The same unified order ticket, now with EXUSD as its quote.
    await expect(page.getByTestId('order-ticket')).toBeVisible();
    await expect(page.getByTestId('order-available')).toContainText('EXKCC'); // the default Sell spends the base token
    await page.getByTestId('order-side-buy').click();
    await expect(page.getByTestId('order-available')).toContainText('EXUSD'); // a buy spends the pair's quote
    // Same places: the title, the book left, the chart in the middle, the ticket right.
    const chart1 = await box(page, 'chart-section');
    const book1 = await box(page, 'pair-book-section');
    const ticket1 = await box(page, 'order-ticket');
    const title1 = await box(page, 'market-pair');
    const stats1 = await box(page, 'market-stats');
    expect(Math.abs(stats1.height - stats0.height)).toBeLessThan(2);
    expect(Math.abs(chart1.x - chart0.x)).toBeLessThan(2);
    expect(Math.abs(chart1.width - chart0.width)).toBeLessThan(2);
    expect(Math.abs(book1.x - book0.x)).toBeLessThan(2);
    expect(Math.abs(book1.width - book0.width)).toBeLessThan(2);
    expect(Math.abs(ticket1.x - ticket0.x)).toBeLessThan(2);
    expect(Math.abs(ticket1.width - ticket0.width)).toBeLessThan(2);
    // The same market bar (one row of the pictures, the pair, the figures:
    // e2e/ui/market-bar.spec.ts, pair-header.spec.ts), so the pair selector stays at the same
    // height.
    expect(Math.abs(title1.y - title0.y)).toBeLessThan(3);
    await expect(page.getByText('Trade against')).toHaveCount(0);

    // The flip control next to the pair swaps base and quote.
    await page.getByTestId('market-flip').click();
    await expect(page).toHaveURL(new RegExp(`#/market/${QUOTE}/${base}$`));
    await expect(pairOf(page)).toHaveAttribute('data-pair', 'EXUSD/EXKCC');
    // Back / forward.
    await page.goBack();
    await expect(pairOf(page)).toHaveAttribute('data-pair', 'EXKCC/EXUSD');
    await page.goBack();
    await expect(pairOf(page)).toHaveAttribute('data-pair', 'EXKCC/KAS');
    await expect(page.getByTestId('order-ticket')).toBeVisible();
    await page.goForward();
    await expect(pairOf(page)).toHaveAttribute('data-pair', 'EXKCC/EXUSD');


    // Picking KAS on the quote side goes back to the token's KAS market, in the same place.
    await pickAsset(page, 'market-quote-select', 'kas');
    await expect(page).toHaveURL(new RegExp(`#/market/${base}$`));
    await expect(pairOf(page)).toHaveAttribute('data-pair', 'EXKCC/KAS');
    const chart2 = await box(page, 'chart-section');
    expect(Math.abs(chart2.x - chart0.x)).toBeLessThan(2);
    expect(Math.abs(chart2.width - chart0.width)).toBeLessThan(2);
  });

  test('the inverted KAS market has the same selector: KAS / TOKEN, a quote change leads to the inverted market of the other token, picking KAS on the left flips', async ({ appPage: page, mock }) => {
    await mock.seed({ pair: true });
    await listBoth(page);
    const base = (await mock.token()).covenant_id;
    await page.goto(`/#/market/${base}`);
    await page.getByTestId('market-flip').click();
    await expect(pairOf(page)).toHaveAttribute('data-pair', 'KAS/EXKCC');
    await expect(page.getByTestId('market-base-select')).toHaveAttribute('data-value', 'kas');
    await expect(page.getByTestId('market-quote-select')).toHaveAttribute('data-value', base);
    // The other token on the quote side: KAS/EXUSD = the EXUSD market, inverted.
    await pickAsset(page, 'market-quote-select', QUOTE);
    await expect(page).toHaveURL(new RegExp(`#/market/${QUOTE}$`));
    await expect(pairOf(page)).toHaveAttribute('data-pair', 'KAS/EXUSD');
    await expect(page.getByTestId('order-ticket')).toHaveAttribute('data-inverted', '1');
    // A token on the left with the other token on the right: the pair.
    await pickAsset(page, 'market-base-select', base);
    await expect(page).toHaveURL(new RegExp(`#/market/${base}/${QUOTE}$`));
    await expect(pairOf(page)).toHaveAttribute('data-pair', 'EXKCC/EXUSD');
    // KAS on the quote side: the native KAS market of the base token.
    await pickAsset(page, 'market-quote-select', 'kas');
    await expect(page).toHaveURL(new RegExp(`#/market/${base}$`));
    await expect(pairOf(page)).toHaveAttribute('data-pair', 'EXKCC/KAS');
    await expect(page.getByTestId('order-ticket')).toHaveAttribute('data-inverted', '0');
  });
});

test.describe('the flip is complete: everything follows the displayed orientation', () => {
  test('price grouping exists in both orientations, merges levels and keeps every amount', async ({ appPage: page, mock }) => {
    await listExkcc(page);
    const base = (await mock.token()).covenant_id;
    await page.goto(`/#/market/${base}`);
    const amounts = async (side: 'asks' | 'bids') =>
      (await page.getByTestId(side === 'asks' ? TESTID.bookAsks : TESTID.bookBids).locator('[data-testid^="book-"]').evaluateAll((els) => els.map((e) => Number((e as HTMLElement).dataset.amount)))).reduce((a, b) => a + b, 0);
    const rows = (side: 'asks' | 'bids') => page.getByTestId(side === 'asks' ? TESTID.bookAsks : TESTID.bookBids).locator('[data-testid^="book-"]');
    for (const flipped of [false, true]) {
      if (flipped) await page.getByTestId('market-flip').click();
      const group = page.getByTestId('book-group');
      await expect(group).toBeVisible();
      await chooseOption(group, { index: 0 });
      await expect(rows('asks')).toHaveCount(10);
      const askAmount = await amounts('asks');
      const bidAmount = await amounts('bids');
      await chooseOption(group, { index: 3 });
      await expect.poll(() => rows('asks').count()).toBeLessThan(10);
      expect(await rows('bids').count()).toBeLessThan(10);
      expect(await amounts('asks')).toBe(askAmount);
      expect(await amounts('bids')).toBe(bidAmount);
      // The option labels are steps of the shown price unit.
      const labels = await optionLabels(group);
      expect(labels).toHaveLength(4);
      if (flipped) expect(Number(labels[3]!.replace(/,/g, ''))).toBeGreaterThanOrEqual(0.1);
      await chooseOption(group, { index: 0 });
    }
  });

  test('a click on a grouped inverted level still prefills a native order that reaches the whole group', async ({ appPage: page, mock }) => {
    await fund(mock, 'alice');
    await listExkcc(page);
    const base = (await mock.token()).covenant_id;
    await page.goto(`/#/market/${base}`);
    await connectWallet(page);
    await page.getByTestId('market-flip').click();
    await chooseOption(page.getByTestId('book-group'), { index: 3 });
    const bid = page.getByTestId(TESTID.bookBids).getByTestId('book-bid-row').first();
    // Displayed bids are the native asks (0.0251 ..): the grouped level's native price is at or
    // above its highest ask.
    const nativePrice = Number(await bid.getAttribute('data-native-price'));
    // The ticket's side is the user's: shown Sell (native buy) chosen first, and the click keeps
    // it.
    await page.getByTestId('order-side-sell').click();
    await expect(page.getByTestId('order-ticket')).toHaveAttribute('data-side', 'buy');
    await bid.click();
    await expect(page.getByTestId('order-ticket')).toHaveAttribute('data-side', 'buy');
    // The best displayed bid bucket is 39 tokens per KAS (native asks 0.0251 .. 0.0256 = 39.84 ..
    // 39.06 fall into it): the buy it prefills must reach the highest of them.
    await expect(bid).toHaveAttribute('data-price', '39.000');
    const nativeText = await page.getByTestId('order-price-native').innerText();
    expect(num(nativeText.match(/([0-9.]+) KAS per/)![1])).toBeGreaterThanOrEqual(0.0256 - 1e-9);
    expect(nativePrice).toBeGreaterThanOrEqual(2_560_000);
  });

  test('the book notes follow the orientation, in both', async ({ appPage: page, mock }) => {
    await listExkcc(page);
    const base = (await mock.token()).covenant_id;
    await page.goto(`/#/market/${base}`);
    // The book's notes are behind the Size column's "?" (no line under the book).
    const help = page.getByTestId('book-size-help');
    const panel = page.getByTestId('book-size-help-panel');
    await expect(page.locator('.ob-foot')).toHaveCount(0);
    await help.click();
    await expect(panel).toContainText(/the ticket keeps its buy or sell side/);
    await page.keyboard.press('Escape');
    await page.getByTestId('market-flip').click();
    await help.click();
    await expect(panel).toContainText(/the ticket keeps its buy or sell side/);
    await expect(panel).not.toContainText(/buy orders hold a KAS budget/);
  });

  test('the ticket in the inverted market: the quantity shows its KAS value, the tip says what it is, the type help speaks of the displayed Buy / Sell', async ({ appPage: page, mock }) => {
    await fund(mock, 'alice');
    await listExkcc(page);
    const base = (await mock.token()).covenant_id;
    await page.goto(`/#/market/${base}`);
    await connectWallet(page);
    const ticket = page.getByTestId('order-ticket');
    const help = page.getByTestId('order-type-help');

    // Native: the wording of a token market.
    await expect(page.locator('.field', { has: page.getByTestId('order-tip') }).locator('.tk-unit')).toContainText('KAS per EXKCC');
    await chooseOption(page.getByTestId('order-type'), 'close');
    await expect(help).toContainText('Sells your tokens at market');
    await chooseOption(page.getByTestId('order-type'), 'twap');
    await expect.poll(() => optionLabel(page.getByTestId('order-type'), 'twap')).toBe('TWAP (sell in slices)');
    await chooseOption(page.getByTestId('order-type'), 'limit');

    // Inverted.
    await page.getByTestId('market-flip').click();
    await expect(ticket).toHaveAttribute('data-inverted', '1');
    // The amount counts the shown base, KAS. The line below it says the token amount the order is
    // built with.
    await expect(page.locator('.field', { has: page.getByTestId(TESTID.orderAmount) }).locator('.tk-unit')).toHaveText('KAS');
    await page.getByTestId(TESTID.orderAmount).fill('0.12');
    await page.getByTestId(TESTID.orderPrice).fill('25'); // 25 EXKCC per KAS = 0.04 KAS per EXKCC
    // 0.12 KAS at 0.04 KAS per EXKCC = 3 EXKCC.
    await expect(page.getByTestId('order-amount-tokens')).toHaveText('= 3 EXKCC at your price');
    // The tip is an amount of KAS per token traded. Its share of the KAS traded is shown.
    await expect(page.locator('.field', { has: page.getByTestId('order-tip') }).locator('.tk-unit')).toContainText('KAS per EXKCC traded');
    await expect(page.locator('.field', { has: page.getByTestId('order-tip') }).locator('.tk-unit')).not.toHaveText('KAS per EXKCC');
    await fillFields(page, { tip: '0.001' }); // the tip sits in Advanced options
    await expect(page.getByTestId('order-tip-share')).toContainText('2.5%');
    await expect(page.getByTestId('order-available')).toBeVisible();
    // The helps.
    await chooseOption(page.getByTestId('order-type'), 'close');
    await expect(help).toContainText('Buys KAS with all your EXKCC');
    await expect(help).not.toContainText('Sells your tokens');
    await expect.poll(() => optionLabel(page.getByTestId('order-type'), 'twap')).toBe('TWAP (buy KAS in slices)');
    await expect.poll(() => optionLabel(page.getByTestId('order-type'), 'dca')).toBe('DCA (sell KAS in slices)');
    await chooseOption(page.getByTestId('order-type'), 'stopMarket');
    await expect(help).toContainText('Buy stop: at or above; Sell stop: at or below');
    await expect(help).not.toContainText('a sell order resting at or below your stop');
    await chooseOption(page.getByTestId('order-type'), 'limit');
    await expect(page.locator('.field', { has: page.getByTestId('order-tip') })).toContainText('a Buy receives the KAS minus the tip');
  });
});

