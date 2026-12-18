// A landing-only host (config `landingOnlyHosts`, resolved to `landingOnly`): every route shows the
// landing page, with no link into the app, and the page starts none of the app's services (no
// engine, SDK, node, indexer or registry request). A host that is not listed keeps the app.
// The e2e host is 127.0.0.1.
import type { Page } from '@playwright/test';
import { expect, test } from '../fixtures';

test.use({ autoOpen: false });

const TOKEN = 'a'.repeat(64);

/** Links into the app: every `#/...` link but the brand's and the skip link's `#/` (they scroll or focus in place). */
const appLinks = (page: Page) => page.locator('a[href^="#"]:not([href="#/"])');

test.describe('a listed host', () => {
  test.use({ appConfig: { landingOnlyHosts: ['127.0.0.1'] } });

  test('every route is the landing page, with no link into the app and no app request', async ({ appPage: page, mock }) => {
    const requests: string[] = [];
    page.on('request', (r) => requests.push(r.url()));
    for (const hash of ['#/market', '#/portfolio', '#/activity', '#/settings', '#/create', '#/support', '#/disclaimer', `#/market/${TOKEN}?ticket=buy`, '#/portfolio/recover', '']) {
      await page.goto(`/${hash}`);
      const landing = page.getByTestId('landing');
      await expect(landing, hash).toBeVisible();
      await expect(landing).toHaveAttribute('data-network', 'testnet-10');
      await expect(page.getByRole('heading', { level: 1, name: 'Decentralized order book on Kaspa.' })).toBeVisible();
      // the shared frame, as on the landing page of the app, without the app's shell
      await expect(page.getByTestId('landing-nav')).toBeVisible();
      await expect(page.getByTestId('network-chip')).toBeVisible();
      await expect(page.getByTestId('theme-toggle')).toBeVisible();
      await expect(page.getByTestId('footer')).toHaveAttribute('data-context', 'landing');
      await expect(page.getByTestId('brand')).toHaveCount(0);
      await expect(page.getByTestId('nav-market')).toHaveCount(0);
      await expect(page.getByTestId('token-list-view')).toHaveCount(0);
      // no "Open the app", in the header, the hero or the closing call to action, and no other
      // in-app link (the footer's App, Support and Disclaimer)
      await expect(page.getByTestId('landing-open-app')).toHaveCount(0);
      await expect(page.getByTestId('landing-cta')).toHaveCount(0);
      await expect(page.getByTestId('footer-disclaimer')).toHaveCount(0);
      await expect(appLinks(page)).toHaveCount(0);
      // the external links stay: GitHub in the header, the hero and the footer, the disclaimer
      // paragraph and the public API
      await expect(page.getByTestId('landing-nav').getByRole('link', { name: 'GitHub' })).toHaveAttribute('href', /^https:\/\/github\.com\//);
      await expect(page.locator('.lp-ctas').first().getByRole('link', { name: 'GitHub' })).toBeVisible();
      await expect(page.getByTestId('landing-disclaimer')).toContainText('Open review.');
      await expect(page.getByTestId('landing-api')).toHaveAttribute('href', `${mock.url}/v1/health`);
    }
    // a hash change on the page keeps it
    await page.evaluate(() => {
      location.hash = '#/market';
    });
    await expect(page.getByTestId('landing')).toBeVisible();
    await expect(page.getByTestId('token-list-view')).toHaveCount(0);
    // no service behind it: no test hook, nothing asked of the mock indexer, node or registry, no
    // engine or SDK loaded
    expect(await page.evaluate(() => (window as { __kob?: unknown }).__kob === undefined)).toBe(true);
    expect(requests.filter((u) => u.startsWith(mock.url))).toEqual([]);
    expect(requests.filter((u) => /\.wasm(\?|$)/.test(u))).toEqual([]);
  });

  test('the phone layout keeps the same header row without "Open the app"', async ({ appPage: page }) => {
    await page.setViewportSize({ width: 390, height: 844 });
    await page.goto('/#/market');
    await expect(page.getByTestId('landing')).toBeVisible();
    await expect(page.getByTestId('network-chip')).toHaveText('tn10 · open review');
    await expect(page.getByTestId('landing-open-app')).toHaveCount(0);
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth), 'no horizontal scroll').toBe(true);
  });
});

test.describe('a host that is not listed', () => {
  test.use({ appConfig: { landingOnlyHosts: ['kob.example.org'] } });

  test('keeps the app: the landing page at the empty hash with "Open the app", the app on every other route', async ({ appPage: page }) => {
    await page.goto('/');
    await expect(page.getByTestId('landing')).toBeVisible();
    await expect(page.getByTestId('landing-open-app')).toHaveAttribute('href', '#/market');
    await expect(page.getByTestId('landing-cta').first()).toHaveAttribute('href', '#/market');
    await page.goto('/#/market');
    await expect(page.getByTestId('token-list-view')).toBeVisible();
    await expect(page.getByTestId('brand')).toBeVisible();
    await expect(page.getByTestId('landing')).toHaveCount(0);
    await page.goto('/#/portfolio');
    await expect(page.getByTestId('main')).toHaveAttribute('data-route', '#/portfolio');
    await expect(page.getByTestId('landing')).toHaveCount(0);
  });
});
