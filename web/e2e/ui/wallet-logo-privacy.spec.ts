// A creator-hosted logo of a token the connected wallet holds loads only for a token the user
// acquired (an order placed in this browser or a transaction signed here names it) or chose to
// show ("Show logo", kept per token in this browser), in the wallet views and the market views
// alike. A token dusted to the address shows its letter and makes no request to the creator's
// host, listed or not. Market views load other tokens' logos as usual.
// Mock stack, kascov mocked (e2e/helpers/kascov.ts).
import { expect, test } from '../fixtures';
import { connectWallet, TOKEN } from '../helpers/env';
import { mockKascov, PNG } from '../helpers/kascov';
import { seedPortfolio } from '../helpers/portfolio-seed';

test.use({ autoOpen: false });

const DUST = 'd5'.repeat(32);
const OWN_URL = 'https://assets.example/own.png';
const DUST_URL = 'https://assets.example/dust.png';

test('wallet views: an acquired token loads its creator-hosted logo, a dusted one waits for "Show logo"', async ({ appPage: page, mock }) => {
  const own = (await mock.token()).covenant_id;
  await seedPortfolio(mock);
  await mock.seed({ tokens: [{ ticker: 'DUST', covenant_id: DUST, program: 'KCC20Ref', template_id: 'KCC20Ref', extension_commitment: 'ee'.repeat(32), powers: [], decimals: null, order_scale: 100_000_000 }] });
  await mock.giveTokens('alice', 5n * TOKEN, { token: DUST });
  const log = await mockKascov(page, {
    tokens: [
      { covenant_id: own, claimed_ticker: 'OWN', claimed_image: OWN_URL },
      { covenant_id: DUST, claimed_ticker: 'DUST', claimed_image: DUST_URL },
    ],
    hosts: { [OWN_URL]: PNG, [DUST_URL]: PNG },
  });
  await page.goto('/#/portfolio');
  await connectWallet(page, 'kasware');
  await page.getByTestId('orders-tab-balances').click();

  // The seeded orders of OWN are only listed under the key by the indexer, which anyone can make
  // happen, so they acquire nothing.
  const ownIcon = page.getByTestId(`token-icon-${own}`).first();
  await expect(ownIcon).toHaveAttribute('data-icon', 'withheld');
  // A transaction signed here that took, placed or spent OWN acquired it (what the send stores).
  await page.evaluate((id) => localStorage.setItem('kob.logo.acted', JSON.stringify([id])), own);
  await page.reload();
  await connectWallet(page, 'kasware');
  await page.getByTestId('orders-tab-balances').click();
  await expect(ownIcon).toHaveAttribute('data-icon', 'creator-image');
  const dust = page.getByTestId(`token-icon-${DUST}`).first();
  await expect(dust).toHaveAttribute('data-icon', 'withheld');
  await expect(dust).toHaveAttribute('role', 'button');
  await page.waitForTimeout(500);
  expect(log.requests).toContain(OWN_URL);
  expect(log.requests).not.toContain(DUST_URL);

  // One click shows it and remembers the choice for the token.
  await dust.click();
  await expect(dust).toHaveAttribute('data-icon', 'creator-image');
  await expect.poll(() => log.requests.includes(DUST_URL)).toBe(true);
  expect(await page.evaluate(() => localStorage.getItem('kob.logo.shown'))).toContain(DUST);
  await page.reload();
  await connectWallet(page, 'kasware');
  await page.getByTestId('orders-tab-balances').click();
  await expect(page.getByTestId(`token-icon-${DUST}`).first()).toHaveAttribute('data-icon', 'creator-image');
});

test('market views are not gated', async ({ appPage: page, mock }) => {
  await mock.seed({ tokens: [{ ticker: 'DUST', covenant_id: DUST, program: 'KCC20Ref', template_id: 'KCC20Ref', extension_commitment: 'ee'.repeat(32), powers: [], decimals: null, order_scale: 100_000_000 }] });
  const log = await mockKascov(page, { tokens: [{ covenant_id: DUST, claimed_ticker: 'DUST', claimed_image: DUST_URL }], hosts: { [DUST_URL]: PNG } });
  await page.goto('/#/market');
  const icon = page.getByTestId(`token-icon-${DUST}`);
  await icon.scrollIntoViewIfNeeded();
  await expect(icon).toHaveAttribute('data-icon', 'creator-image');
  expect(log.requests).toContain(DUST_URL);
});

test('a token only the wallet holds, which no list names, waits for "Show logo" in the market list and on its page', async ({ appPage: page, mock }) => {
  // The creator sent one unit and placed no order, so only the holder's own list has a row for it.
  await mock.seed({ tokens: [{ ticker: '', covenant_id: DUST, program: 'KCC20Ref', extension_commitment: 'ee'.repeat(32), decimals: null, hidden: true }] });
  await mock.giveTokens('alice', 1n, { token: DUST });
  const log = await mockKascov(page, { tokens: [{ covenant_id: DUST, claimed_ticker: 'DUST', claimed_image: DUST_URL }], hosts: { [DUST_URL]: PNG } });
  await page.goto('/#/market');
  await connectWallet(page, 'kasware');
  const row = page.getByTestId(`token-row-${DUST}`);
  await expect(row).toBeVisible({ timeout: 20_000 });
  await expect(row).toHaveAttribute('data-source', 'held');
  const icon = row.getByTestId(`token-icon-${DUST}`);
  await icon.scrollIntoViewIfNeeded();
  await expect(icon).toHaveAttribute('data-icon', 'withheld');

  await page.getByTestId(`token-link-${DUST}`).click();
  await expect(page.getByTestId('token-page')).toBeVisible();
  await expect(page.getByTestId('token-identity').getByTestId(`token-icon-${DUST}`)).toHaveAttribute('data-icon', 'withheld');
  await expect(page.getByTestId('token-logo-section')).toHaveCount(0);
  await page.waitForTimeout(500);
  expect(log.requests).not.toContain(DUST_URL);
});

test('a listed token the wallet only received is not asked of its creator\'s host: list, token page, pair page', async ({ appPage: page, mock }) => {
  // The creator lists the token with one small ask (and one naming the wallet as its
  // maker, which anyone can fund), then sends the wallet one unit. The row is the indexer's, not a
  // held-only row, and its logo must still wait for "Show logo" everywhere (finding R2B-M1).
  const quote = (await mock.token()).covenant_id;
  await mock.seed({
    tokens: [{ ticker: 'DUST', covenant_id: DUST, program: 'KCC20Ref', template_id: 'KCC20Ref', extension_commitment: 'ee'.repeat(32), powers: [], decimals: null, order_scale: 100_000_000 }],
    orders: [
      { token: DUST, side: 'ask', maker: 'bob', amount: TOKEN.toString(), price: 1_000_000 },
      { token: DUST, side: 'ask', maker: 'alice', amount: TOKEN.toString(), price: 1_100_000 },
    ],
  });
  await mock.giveTokens('alice', 1n, { token: DUST });
  let hits = 0;
  const log = await mockKascov(page, { tokens: [{ covenant_id: DUST, claimed_ticker: 'DUST', claimed_image: DUST_URL }], hosts: { [DUST_URL]: PNG } });
  await page.route('https://assets.example/**', (r) => {
    hits++;
    return r.abort();
  });
  // Connected first: before a wallet is connected a logo tells its host no address.
  await page.goto('/#/settings');
  await connectWallet(page, 'kasware');
  await page.evaluate(() => (location.hash = '#/market'));
  const row = page.getByTestId(`token-row-${DUST}`);
  await expect(row).toHaveAttribute('data-held', '1', { timeout: 20_000 });
  await expect(row).toHaveAttribute('data-source', 'indexer');
  const icon = row.getByTestId(`token-icon-${DUST}`);
  await icon.scrollIntoViewIfNeeded();
  await expect(icon).toHaveAttribute('data-icon', 'withheld');

  await page.getByTestId(`token-link-${DUST}`).click();
  await expect(page.getByTestId('token-page')).toBeVisible();
  await expect(page.getByTestId('token-identity').getByTestId(`token-icon-${DUST}`)).toHaveAttribute('data-icon', 'withheld');
  await expect(page.getByTestId('token-logo-section')).toHaveCount(0);

  await page.evaluate((h) => (location.hash = h), `#/market/${DUST}/${quote}`);
  await expect(page.getByTestId('pair-base-identity').getByTestId(`token-icon-${DUST}`)).toHaveAttribute('data-icon', 'withheld');
  await page.waitForTimeout(500);
  expect(hits).toBe(0);
  expect(log.requests).not.toContain(DUST_URL);
});

test('a token only in an order naming the key is not asked of its creator\'s host: Portfolio, token page, Activity "Mine"', async ({ appPage: page, mock }) => {
  // The creator funds an ask of its token that names the wallet as its maker. The wallet
  // holds no unit (the custody is owned by the order), and the order was not placed here (finding R3B-M1).
  await mock.seed({
    tokens: [{ ticker: 'DUST', covenant_id: DUST, program: 'KCC20Ref', template_id: 'KCC20Ref', extension_commitment: 'ee'.repeat(32), powers: [], decimals: null, order_scale: 100_000_000 }],
    orders: [{ token: DUST, side: 'ask', maker: 'alice', amount: TOKEN.toString(), price: 1_100_000 }],
  });
  let hits = 0;
  const log = await mockKascov(page, { tokens: [{ covenant_id: DUST, claimed_ticker: 'DUST', claimed_image: DUST_URL }], hosts: { [DUST_URL]: PNG } });
  await page.route('https://assets.example/**', (r) => {
    hits++;
    return r.abort();
  });
  await page.goto('/#/settings');
  await connectWallet(page, 'kasware');
  // The Portfolio lists the order (adopted from the indexer): its token is the wallet's from then on.
  await page.evaluate(() => (location.hash = '#/portfolio/open'));
  await expect(page.getByTestId('orders-list').getByTestId(`token-icon-${DUST}`).first()).toHaveAttribute('data-icon', 'withheld', { timeout: 20_000 });
  await page.evaluate(() => (location.hash = '#/market'));
  const row = page.getByTestId(`token-row-${DUST}`);
  await expect(row).toBeVisible({ timeout: 20_000 });
  const listIcon = row.getByTestId(`token-icon-${DUST}`);
  await listIcon.scrollIntoViewIfNeeded();
  await expect(listIcon).toHaveAttribute('data-icon', 'withheld');
  await page.getByTestId(`token-link-${DUST}`).click();
  await expect(page.getByTestId('token-page')).toBeVisible();
  await expect(page.getByTestId('token-identity').getByTestId(`token-icon-${DUST}`)).toHaveAttribute('data-icon', 'withheld', { timeout: 20_000 });
  await expect(page.getByTestId('token-logo-section')).toHaveCount(0);

  await page.evaluate(() => (location.hash = '#/activity'));
  const mine = page.getByTestId('activity-mine');
  await expect(mine).toBeVisible();
  if ((await mine.getAttribute('aria-pressed')) !== 'true') await mine.click();
  const icon = page.getByTestId('activity-list').getByTestId('activity-row').first().locator('[data-icon]').first();
  // Activity icons name no kascov listing, so without a KCC-23 declaration the mock has no logo for it: a letter or the withheld control, never the picture.
  await expect(icon).toHaveAttribute('data-icon', /^(withheld|letter)$/, { timeout: 20_000 });
  await page.waitForTimeout(500);
  expect(hits).toBe(0);
  expect(log.requests).not.toContain(DUST_URL);
});
