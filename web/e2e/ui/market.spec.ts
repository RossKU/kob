// Smoke specs of the shell and the market views against the mock stack (seeded book: token EXKCC,
// 10 levels per side, 8 fills).
// Per-order-type specs belong to the ticket work. Here: the list, the token page, live status,
// wallet, the shared-ticker note, health entries of the bell.
import { expect, test, TEST_KEYS, closeBell, statusEntry } from '../fixtures';
import { TESTID } from '../testids';
import { clickConnectOption, disconnectWallet } from '../helpers/env';

/**
 * The seeded token as the mock indexer reports it (prices: sompi per whole token, i.e. per 1e8 base
 * units).
 */
async function seeded(mock: import('../fixtures').MockClient) {
  const tok = await mock.token();
  return { id: tok.covenant_id, short: `${tok.covenant_id.slice(0, 4)}…${tok.covenant_id.slice(-4)}` };
}

// `/` is the landing page (config `home`, default `landing`: landing.spec.ts). The token list lives
// at `#/market`.
test.describe('shell and token list', () => {
  test.use({ appPath: '/#/market' });

  test('lists the registry token as its ticker over its shortened covenant id (copyable) with no verification wording', async ({ appPage, mock }) => {
    // A row rises in: its parts are measured at rest.
    await appPage.emulateMedia({ reducedMotion: 'reduce' });
    const { id } = await seeded(mock);
    await expect(appPage.getByTestId(TESTID.navMarket)).toHaveAttribute('aria-current', 'page');
    const row = appPage.getByTestId(`token-row-${id}`);
    await expect(row).toBeVisible();
    await expect(row.getByTestId(`token-link-${id}`)).toHaveText('EXKCC');
    // The identity block: the icon and the fingerprint of the covenant id (its three words are the
    // tooltip and the accessible name).
    await expect(row.getByTestId(`identity-${id}`)).toBeVisible();
    {
      // The fingerprint is 60 % of the icon and centred on it.
      const [icon, fp] = await Promise.all([`token-icon-${id}`, `fingerprint-${id}`].map((t) => row.getByTestId(t).boundingBox()));
      expect(Math.abs(fp!.height / icon!.height - 0.6)).toBeLessThan(0.03);
      expect(Math.abs(fp!.y + fp!.height / 2 - (icon!.y + icon!.height / 2))).toBeLessThan(1.5);
    }
    await expect(row.getByTestId(`fingerprint-${id}`)).toHaveAttribute('aria-label', /^Covenant id fingerprint: [a-z]+ [a-z]+ [a-z]+$/);
    // Token issuance is permissionless and KOB makes no per-token judgement: the row never says
    // verified / official / pending review (a token whose genesis check could not run shows no
    // status at all).
    await expect(row).not.toContainText(/unverified|(?<!Genesis not )verified|official|pending review|registry/i);
    await expect(row.getByTestId('badge-family')).toBeVisible();
    for (const badge of ['verified', 'unverified', 'official', 'pending-review', 'custom-registry', 'not-in-registry']) await expect(row.getByTestId(`badge-${badge}`)).toHaveCount(0);
    await expect(row.locator('[data-testid^="shared-ticker-"]')).toHaveCount(0); // a unique ticker has no note
    await expect(row).toHaveAttribute('data-tradable', '1');
    // The indexer's open order counts are merged in (the split is in the depth cell's tooltip).
    await expect(row.getByTestId(`token-depth-${id}`)).toHaveAttribute('title', /KAS · 11 asks · 11 bids$/);
    // The covenant id is shortened (8 + 8 hex), monospace, with the whole id in its tooltip and
    // behind the copy button. There is no id column, no market / pair column and no size-convention
    // column. The figure headers sort (the list opens by 24 h volume) and the badges sit by the id.
    const hash = row.getByTestId(`token-hash-${id}`);
    await expect(hash).toHaveText(`${id.slice(0, 12)}…${id.slice(-12)}`);
    await expect(hash).toHaveAttribute('title', id);
    await expect(hash).toHaveAttribute('data-value', id);
    await expect(hash).toHaveCSS('font-family', /mono|Consolas|Courier/i);
    await expect(row.getByTestId(`token-hash-${id}-copy`)).toHaveAccessibleName('Copy covenant id');
    await expect(appPage.locator('[data-testid="token-table"] thead th')).toHaveText([/^Token/, /^Price \(KAS\)/, /^24h/, /^24h volume \(KAS\)/, /^Market cap \(KAS\)/, /^Spread/, /^Depth ±2% \(KAS\)/]);
    await expect(row.locator('[data-testid^="token-pair-"]')).toHaveCount(0);
    await expect(appPage.getByTestId('network-badge')).toHaveText('testnet-10');
    // An app page has ONE compact footer line (the paragraph and the non-custodial statement are on
    // the Disclaimer page and the landing page).
    await expect(appPage.getByTestId('footer-statement')).toHaveCount(0);
    await expect(appPage.getByTestId('footer-disclaimer')).toBeVisible();
    expect((await appPage.getByTestId('footer').boundingBox())!.height).toBeLessThan(80);
    // The app's version. The engine of an unreleased build (0.0.0) is not shown as a version.
    await expect(appPage.getByTestId('footer-versions')).toContainText(/^App \d+\.\d+\.\d+/);
    await expect(appPage.getByTestId('footer-versions')).not.toContainText('0.0.0');
  });

  test('search filters, and an unknown route falls back to the list', async ({ appPage, mock }) => {
    const { id } = await seeded(mock);
    await appPage.getByTestId('token-search').fill('zzz');
    await expect(appPage.getByTestId('token-list-empty')).toBeVisible();
    await appPage.getByTestId('token-search').fill('exk');
    await expect(appPage.getByTestId(`token-row-${id}`)).toBeVisible();
    await appPage.goto('/#/definitely-not-a-page');
    await expect(appPage.getByTestId('token-list-view')).toBeVisible();
  });

  test('the status dot in the network chip shows node and indexer health; a press on the chip lists them; nothing else of it stays in the header', async ({ appPage }) => {
    const dot = appPage.getByTestId('status-dot');
    await expect(dot).toHaveAttribute('data-node-level', 'ok');
    await expect(dot).toHaveAttribute('data-indexer-code', 'ok');
    await expect(dot).toHaveAttribute('data-level', 'ok');
    await expect(dot).toHaveAttribute('title', /Node: reachable .* Indexer: following/);
    await expect(appPage.getByTestId('status-popover')).toHaveCount(0);
    await expect(appPage.getByTestId('network-switch').getByTestId('status-dot')).toBeVisible();
    await dot.click();
    await expect(appPage.getByTestId('status-popover')).toBeVisible();
    await expect(appPage.getByTestId('status-node')).toContainText('Node: reachable');
    await expect(appPage.getByTestId('status-indexer')).toContainText('following');
    await appPage.keyboard.press('Escape');
    await expect(appPage.getByTestId('status-popover')).toHaveCount(0);
    await expect(appPage.getByTestId('status-bar')).toHaveCount(0);
  });

  test("the shared-ticker note sits inside the market bar and moves nothing: the bar's height and the y of the book below are the same with and without it", async ({ appPage, mock }) => {
    await appPage.emulateMedia({ reducedMotion: 'reduce' });
    const { id } = await seeded(mock);
    const sizes = [{ width: 1280, height: 900 }, { width: 390, height: 844 }];
    const measure = async (size: { width: number; height: number }) => {
      await appPage.setViewportSize(size);
      await appPage.goto('/#/market/' + id);
      await appPage.reload();
      await expect(appPage.getByTestId('order-book')).toBeVisible();
      await appPage.waitForTimeout(300);
      const [b, below] = await Promise.all([appPage.getByTestId('market-bar').boundingBox(), appPage.getByTestId('order-book').boundingBox()]);
      return { barH: b!.height, barY: b!.y, belowY: below!.y };
    };
    const without = [] as Awaited<ReturnType<typeof measure>>[];
    for (const size of sizes) {
      without.push(await measure(size));
      await expect(appPage.getByTestId('token-shared-ticker')).toHaveCount(0);
    }
    await mock.seed({ tokens: [{ ticker: 'exkcc', covenant_id: 'bb'.repeat(32), extension_commitment: 'cc'.repeat(32), decimals: 8 }] });
    for (const [n, size] of sizes.entries()) {
      const withNote = await measure(size);
      const tag = appPage.getByTestId('market-bar').getByTestId('token-shared-ticker');
      await expect(tag).toBeVisible();
      // One line, inside the bar.
      const [tb, bb] = await Promise.all([tag.boundingBox(), appPage.getByTestId('market-bar').boundingBox()]);
      expect(tb!.height).toBeLessThanOrEqual(16);
      expect(tb!.y).toBeGreaterThanOrEqual(bb!.y);
      expect(tb!.y + tb!.height).toBeLessThanOrEqual(bb!.y + bb!.height);
      expect(withNote).toEqual(without[n]);
    }
  });

  test('two listed tokens with one ticker: the list rows carry no warning (the fingerprints tell them apart), the token page header carries the shared-ticker note (the ticket does not repeat it); a unique ticker has none', async ({ appPage, mock }) => {
    const { id } = await seeded(mock);
    const twin = 'bb'.repeat(32);
    const solo = 'dd'.repeat(32);
    // The twin is found through the indexer only (no registry entry) and reads EXKCC in a different
    // case. SOLO is unique.
    await mock.seed({ tokens: [
      { ticker: 'exkcc', covenant_id: twin, extension_commitment: 'cc'.repeat(32), decimals: 8 },
      { ticker: 'SOLO', covenant_id: solo, extension_commitment: 'cc'.repeat(32), decimals: 8 },
    ] });
    await appPage.reload();
    const note = 'Another token uses this ticker — check the covenant id';
    const regRow = appPage.getByTestId(`token-row-${id}`);
    const twinRow = appPage.getByTestId(`token-row-${twin}`);
    const soloRow = appPage.getByTestId(`token-row-${solo}`);
    await expect(twinRow).toBeVisible();
    await expect(twinRow).toHaveAttribute('data-source', 'indexer');
    // A list row carries no ticker warning: the fingerprints beside the two tickers differ, and the
    // short covenant id is under each.
    for (const r of [regRow, twinRow]) {
      await expect(r.locator('[data-testid^="shared-ticker-"]')).toHaveCount(0);
      await expect(r).not.toContainText('Another token');
    }
    expect(await regRow.getByTestId(`fingerprint-${id}`).getAttribute('data-words')).not.toBe(await twinRow.getByTestId(`fingerprint-${twin}`).getAttribute('data-words'));
    await expect(soloRow).toBeVisible();
    await expect(soloRow.locator('[data-testid^="shared-ticker-"]')).toHaveCount(0);
    // No row says whether a token is verified or official.
    for (const r of [regRow, twinRow, soloRow]) await expect(r).not.toContainText(/unverified|(?<!Genesis not )verified|official|pending review|NOT that token/i);
    // The token page header of the registry token repeats the note. The ticket under it stays free
    // of it.
    await regRow.getByTestId(`token-link-${id}`).click();
    const tag = appPage.getByTestId('market-bar').getByTestId('token-shared-ticker');
    // The bar shows the warning sign alone. Its name carries the short text and the sentence.
    await expect(tag).toHaveText('\u26A0\uFE0E');
    await expect(tag).toHaveAccessibleName(`Shared ticker: check the id: ${note}`);
    await expect(tag).not.toHaveAttribute('title');
    // A tap opens the full sentence in the tip panel.
    await tag.click();
    await expect(appPage.getByTestId('token-shared-ticker-detail')).toHaveText(note);
    await tag.click();
    await expect(appPage.getByTestId('token-shared-ticker-detail')).toHaveCount(0);
    await expect(appPage.getByTestId('ticket-container')).toBeVisible();
    await expect(appPage.getByTestId('ticket-container')).not.toContainText(note);
    // The unique ticker's page has none.
    await appPage.goto(`/#/market/${solo}`);
    await expect(appPage.getByTestId('token-header')).toBeVisible();
    await expect(appPage.getByTestId('token-shared-ticker')).toHaveCount(0);
  });

  test('add an unknown token by covenant id: found through the indexer, listed by its covenant id with no verification wording', async ({ appPage, mock }) => {
    const other = 'dd'.repeat(32);
    await mock.seed({ tokens: [{ ticker: 'NEWT', covenant_id: other, extension_commitment: 'cc'.repeat(32), decimals: 8 }] });
    await appPage.reload();
    // It is already listed by the indexer. Paste an id the indexer does not know first.
    await appPage.getByTestId('add-token').getByRole('button').first().click();
    await appPage.getByTestId('token-add-input').fill('ee'.repeat(32));
    await appPage.getByTestId('token-add-button').click();
    await expect(appPage.getByTestId('token-add-result')).toContainText('lists no token with this covenant id');
    await appPage.getByTestId('token-add-input').fill('nothex');
    await expect(appPage.getByTestId('token-add-button')).toBeDisabled();
    await appPage.getByTestId('token-add-input').fill(other);
    await appPage.getByTestId('token-add-button').click();
    const row = appPage.getByTestId(`token-row-${other}`);
    await expect(row).toHaveAttribute('data-tradable', '0');
    await expect(row).not.toContainText(/unverified|(?<!Genesis not )verified|official|pending review/i);
  });
});

test.describe('token page', () => {
  test('renders the order book with cumulative depth, and trades from seeded mock data', async ({ appPage, mock }) => {
    const { id } = await seeded(mock);
    await appPage.goto('/#/market');
    await appPage.getByTestId(`token-link-${id}`).click();
    await expect(appPage).toHaveURL(new RegExp(`#/market/${id}$`));
    await expect(appPage.getByTestId('token-title')).toContainText('EXKCC');

    const asks = appPage.getByTestId(TESTID.bookAsks).getByTestId('book-ask-row');
    const bids = appPage.getByTestId(TESTID.bookBids).getByTestId('book-bid-row');
    await expect(asks).toHaveCount(10);
    await expect(bids).toHaveCount(10);
    // Asks are displayed with the highest price at the top, the best ask right above the spread.
    // Bids best first.
    const askPrices = (await asks.evaluateAll((els) => els.map((e) => BigInt((e as HTMLElement).dataset.price!)))) as bigint[];
    const bidPrices = (await bids.evaluateAll((els) => els.map((e) => BigInt((e as HTMLElement).dataset.price!)))) as bigint[];
    expect([...askPrices].sort((a, b) => (a > b ? -1 : 1))).toEqual(askPrices);
    expect([...bidPrices].sort((a, b) => (a > b ? -1 : 1))).toEqual(bidPrices);
    // 2_510_000 sompi per whole token at the touch (0.0251 KAS). Bids 2_490_000.
    expect(askPrices.at(-1)).toBe(2_510_000n);
    expect(bidPrices[0]).toBe(2_490_000n);
    await expect(appPage.getByTestId('book-mid')).toHaveAttribute('data-value', '2500000');
    await expect(appPage.getByTestId('book-spread')).toContainText('0.0002');
    // Fixed decimals per column: every price, size and total of the book has the same number of
    // decimals, right-aligned.
    for (const col of [1, 2, 3]) {
      const texts = await appPage.locator('[data-testid="book-asks"] .book-row:not(.book-blank), [data-testid="book-bids"] .book-row:not(.book-blank)').evaluateAll((els, n) => els.map((e) => (e.children[n] as HTMLElement).textContent ?? ''), col);
      const dec = new Set(texts.map((x) => (x.replace(/^~/, '').includes('.') ? x.replace(/^~/, '').split('.')[1]!.length : 0)));
      expect(texts.length).toBeGreaterThan(2);
      expect(dec.size, `column ${col}: ${texts.join(' | ')}`).toBe(1);
    }
    expect(await asks.last().locator('.book-price').evaluate((e) => getComputedStyle(e).textAlign)).toBe('right');
    // The touch level holds two orders (7 EXKCC at 0.0251).
    await expect(asks.last()).toHaveAttribute('data-amount', '700000000');
    await expect(asks.last()).toContainText('2');
    // The bar of the deepest cumulative level is full width.
    await expect(bids.last().locator('.book-bar, i')).toHaveAttribute('style', /width:\s*(100|9\d(\.\d+)?)%/);
    await appPage.getByTestId('book-view-depth').click();
    await expect(appPage.getByTestId('depth-chart').locator('svg')).toBeVisible();
    await appPage.getByTestId('book-view-book').click();

    // The activity log under the grid: the 8 seeded fills (Executions: the fills alone).
    await appPage.getByTestId('activity-actor-executions').click();
    await expect(appPage.getByTestId(TESTID.activityList).locator('[data-testid=activity-row][data-kind=fill]')).toHaveCount(8);
    // Clicking a level prefills the ticket (a stub until the ticket lands): it must not break the
    // page.
    await asks.last().click();
    await expect(appPage.getByTestId('token-page')).toBeVisible();
  });

  test('the market page starts with its title bar: no "All tokens" line (the nav bar leads to the list)', async ({ appPage, mock }) => {
    const { id } = await seeded(mock);
    await appPage.goto(`/#/market/${id}`);
    await expect(appPage.getByTestId('token-page')).toBeVisible();
    await expect(appPage.getByTestId('token-back')).toHaveCount(0);
    await expect(appPage.getByTestId('token-page').getByText('All tokens')).toHaveCount(0);
    // The first thing in the page is the title bar.
    const page = (await appPage.getByTestId('token-page').boundingBox())!;
    const title = (await appPage.getByTestId('market-pair').boundingBox())!;
    expect(title.y - page.y).toBeLessThan(40);
    await appPage.getByTestId(TESTID.navMarket).click();
    await expect(appPage.getByTestId('token-list-view')).toBeVisible();
  });

  test('shows the header facts, template verification against the pinned hash, and that a token the example registry marks pending-review is tradable, with no caveat', async ({ appPage, mock }) => {
    const { id } = await seeded(mock);
    await appPage.goto(`/#/market/${id}`);
    await expect(appPage.getByTestId('token-scale')).toContainText('per 1 EXKCC (8 decimals)');
    await expect(appPage.getByTestId('token-untradable')).toHaveCount(0);
    await expect(appPage.getByTestId('token-header')).not.toContainText(/unverified|(?<!Genesis not )verified|official|pending review/i);
    await expect(appPage.getByTestId('ticket-unavailable')).toHaveCount(0);
    await expect(appPage.getByTestId('ticket-container')).toBeVisible();
    // An unknown tick is no row (not "Tick: -"). The Program row is one plain line (what it runs,
    // how that was established), and the template checks are folded in "Status and checks" (one
    // line while folded, never a panel as tall as the facts beside it), the verdict inside.
    await expect(appPage.getByTestId('token-tick')).toHaveCount(0);
    await expect(appPage.getByTestId('token-details')).not.toContainText('Tick');
    // The verification state is a row of its own, shown without a click; the program's name (and the
    // scale, the tick ...) is behind the closed "Details".
    await expect(appPage.getByTestId('token-verification')).toBeVisible();
    await expect(appPage.getByTestId('token-verification')).toHaveText('template matched');
    await expect(appPage.getByTestId('token-program')).toBeHidden();
    await appPage.getByTestId('token-details-more').locator('summary').click();
    await expect(appPage.getByTestId('token-program')).toBeVisible();
    await expect(appPage.getByTestId('token-program')).toHaveText('KCC-20 (KOB reference, 8x8)');
    await expect(appPage.getByTestId('token-scale')).toBeVisible();
    await expect(appPage.getByTestId('template-verification')).toBeHidden();
    await expect(appPage.getByTestId('tpl-summary')).toHaveCount(0);
    const folded = (await appPage.getByTestId('token-status-details').boundingBox())!;
    expect(folded.height, 'folded status').toBeLessThan(70);
    await appPage.getByTestId('token-status-details').getByRole('button').first().click();
    await expect(appPage.getByTestId('template-verification')).toBeVisible();
    await expect(appPage.getByTestId('tpl-registry-hash')).toHaveText(/^[0-9a-f]{64}$/);
    await expect(appPage.getByTestId('tpl-pinned-hash')).toHaveText(await appPage.getByTestId('tpl-registry-hash').innerText());
    await expect(appPage.getByTestId('tpl-verdict')).toContainText('matches');
  });

  test('live indicator: the WebSocket feed connects, and a new fill refreshes the trades without a reload', async ({ appPage, mock }) => {
    const { id } = await seeded(mock);
    await appPage.goto(`/#/market/${id}`);
    await expect(appPage.getByTestId('live-indicator')).toHaveText('Live');
    await appPage.getByTestId('activity-actor-executions').click();
    const trades = appPage.getByTestId(TESTID.activityList).locator('[data-testid=activity-row][data-kind=fill]');
    await expect(trades).toHaveCount(8);
    const [ask] = await mock.ordersOf('maker', 'active');
    await mock.fill(ask.covenant_id);
    await expect(trades).toHaveCount(9);
  });

  test('falls back to polling when the socket is down, and says so', async ({ appPage, mock }) => {
    const { id } = await seeded(mock);
    await appPage.goto(`/#/market/${id}`);
    await expect(appPage.getByTestId('live-indicator')).toHaveText('Live');
    await mock.closeSockets();
    await expect(appPage.getByTestId('live-indicator')).toContainText('5 s', { timeout: 15_000 });
  });

  // A token whose every order has ended at scale 10^6 keeps that scale: the page must not offer a
  // "first order" with entered decimals again.
  test('an open-list token whose every order has ended keeps the scale its first order set: the ticket, no first-order decimals', async ({ appPage, mock }) => {
    const id = 'e1'.repeat(32);
    await mock.seed({
      tokens: [{ ticker: '', covenant_id: id, program: 'KCC20Ref_8x8', template_id: 'KCC20Ref_8x8', extension_commitment: 'ee'.repeat(32), powers: [], decimals: null, order_scale: 1_000_000 }],
      orders: [{ token: id, side: 'ask', amount: 2_000_000, price: 3_000_000, history: 'cancelled' }],
    });
    const row = (await mock.tokens()).find((t) => t.covenant_id === id) as { market_scale?: number | null; open_asks?: number } | undefined;
    expect(row).toMatchObject({ market_scale: 1_000_000, open_asks: 0 });
    await appPage.goto(`/#/market/${id}`);
    await expect(appPage.getByTestId('ticket-container')).toBeVisible();
    await expect(appPage.getByTestId('first-order')).toHaveCount(0);
    await expect(appPage.getByTestId('first-order-entered')).toHaveCount(0);
    // the scale is the indexer's market scale, said as its word (R9FB3-2)
    await expect(appPage.getByTestId('badge-family')).toHaveAttribute('title', /the price scale the indexer reports for its market/);
  });

  test('an unknown covenant id is reported, not blank', async ({ appPage }) => {
    await appPage.goto(`/#/market/${'ab'.repeat(32)}`);
    await expect(appPage.getByTestId('token-not-found')).toBeVisible();
    await appPage.goto('/#/market/xyz');
    await expect(appPage.getByTestId('banner-bad-token')).toBeVisible();
  });
});

test.describe('wallet', () => {
  test('connecting the wallet shows its address and network; disconnect returns to the connect button', async ({ appPage }) => {
    const connect = appPage.getByTestId('wallet-connect');
    await expect(connect).toBeVisible();
    await connect.click(); // the pick: the installed extension and the private key (founder 2026-11-11)
    await expect(appPage.getByTestId('wallet-choose').getByRole('button')).toHaveText(['Connect KasWare', 'Private key']);
    await expect(appPage.getByTestId(TESTID.walletConnectKaspire)).toHaveCount(0); // only the installed wallet is offered
    await appPage.getByTestId(TESTID.walletConnectKasware).click();
    const addr = appPage.getByTestId(TESTID.walletAddress);
    await expect(addr).toBeVisible();
    await expect(addr).toHaveAttribute('data-value', TEST_KEYS.alice.testnetAddress);
    // The chip's text is the address with its network prefix and the start of its body, then an
    // ellipsis (never cut in the middle). The full address is its value.
    await expect(addr).toContainText(/^kaspatest:q\w{11}…$/);
    await expect(addr).not.toHaveText(TEST_KEYS.alice.testnetAddress); // shortened
    // The wallet's name is no label of the address: it is the wallet icon's tooltip.
    await expect(appPage.getByTestId('wallet-connected')).not.toContainText('KasWare');
    await expect(appPage.getByTestId('wallet-kind')).toHaveAttribute('title', 'Connected with: KasWare');
    // The wallet's network is shown only when it differs from the app's.
    await expect(appPage.getByTestId('wallet-network')).toHaveCount(0);
    await expect(appPage.getByTestId('wallet-connected')).toHaveAttribute('data-network', 'testnet-10');
    await expect(appPage.getByTestId('banner-network-mismatch')).toHaveCount(0);
    await disconnectWallet(appPage);
    await expect(appPage.getByTestId('wallet-connect')).toBeVisible();
  });

  test.describe('wallet on the wrong network', () => {
    // The wallet refuses to switch (KasWare cannot always be switched by a page): the app must
    // block trading and say how to fix it.
    test.use({ walletOptions: { network: 'mainnet', allowNetworkSwitch: false } });
    test('blocks trading and explains how to fix it', async ({ appPage }) => {
      await clickConnectOption(appPage, TESTID.walletConnectKasware);
      await expect(appPage.getByTestId(TESTID.walletNetwork)).toHaveText('mainnet');
      const banner = appPage.getByTestId('banner-network-mismatch');
      await expect(banner).toContainText('testnet-10');
      await expect(banner).toContainText('Switch the network in your wallet settings');
      await appPage.goto('/#/portfolio');
      await expect(appPage.getByTestId('orders-network-blocked')).toBeVisible();
    });
  });

  test.describe('no wallet installed', () => {
    test.use({ walletId: null });
    test('the bar is ONE Connect button; with no extension it opens the private key entry at once: no menu, no "no wallet detected" step', async ({ appPage }) => {
      const bar = appPage.getByTestId('wallet-connect-list');
      await expect(bar.getByRole('button')).toHaveText(['Connect']);
      await expect(appPage.getByTestId('wallet-install-hint')).toHaveCount(0);
      await expect(appPage.getByTestId(TESTID.walletConnectKasware)).toHaveCount(0);
      await bar.getByRole('button').click();
      await expect(appPage.getByTestId('signer-overlay')).toBeVisible();
      await expect(appPage.getByTestId('wallet-dialog')).toHaveCount(0);
      // The one line of caution is in the entry form.
      await expect(appPage.frameLocator('[data-testid="signer-frame"]').getByTestId('signer-guide')).toContainText('Testnet and small amounts only');
    });

    test.describe('phone width', () => {
      test.use({ viewport: { width: 375, height: 800 } });
      test('one "Connect" button goes straight to the private key entry: no sheet, no explanation of what is missing', async ({ appPage }) => {
        const bar = appPage.getByTestId('wallet-connect-list');
        await expect(bar.getByRole('button')).toHaveText(['Connect']);
        await expect(appPage.getByTestId('wallet-install-hint')).toHaveCount(0);
        await bar.getByTestId('wallet-connect').click();
        await expect(appPage.getByTestId('signer-overlay')).toBeVisible();
        await expect(appPage.getByTestId('wallet-sheet')).toHaveCount(0);
        await expect(appPage.getByTestId('wallet-dialog')).toHaveCount(0);
      });
    });
  });
});

test.describe('health status', () => {
  // The indexer's own entries and marks: the automatic standalone fallback
  // (e2e/ui/standalone.spec.ts) would replace them once a bad state persists.
  test.use({ autoOpen: false, appConfig: { standalone: { auto: false } } });

  test('a lagging or stale indexer is one entry of the bell and the dot (red: no fallback to the node here); the book carries no mark of its own', async ({ appPage, mock }) => {
    await mock.setHealth('following', 20_000); // 2000 s behind
    await appPage.goto('/#/market');
    await expect(await statusEntry(appPage, 'banner-indexer')).toContainText('behind');
    await closeBell(appPage);
    await expect(appPage.getByTestId('status-dot')).toHaveAttribute('data-indexer-level', 'bad');
    await expect(appPage.getByTestId('status-dot')).toHaveAttribute('data-level', 'bad');
    const { id } = await seeded(mock);
    await appPage.goto(`/#/market/${id}`);
    await expect(appPage.getByTestId(TESTID.bookAsks)).toBeVisible(); // degraded, not blank
    await expect(appPage.getByTestId('book-stale')).toHaveCount(0);
  });

  test('the lag warning shows only when the indexer is more than 2 min behind (whatever state it reports)', async ({ appPage, mock }) => {
    const { id } = await seeded(mock);
    await mock.setHealth('catching_up', 400); // 40 s behind: nothing to announce
    await appPage.goto(`/#/market/${id}`);
    await expect(appPage.getByTestId('status-dot')).toHaveAttribute('data-indexer-level', 'ok');
    await expect(await statusEntry(appPage, 'banner-indexer')).toHaveCount(0);
    await mock.setHealth('following', 1190); // 119 s
    await appPage.reload();
    await expect(appPage.getByTestId('status-dot')).toHaveAttribute('data-indexer-level', 'ok');
    await expect(await statusEntry(appPage, 'banner-indexer')).toHaveCount(0);
    await mock.setHealth('following', 1300); // 130 s: announced
    await appPage.reload();
    await expect(await statusEntry(appPage, 'banner-indexer')).toContainText('behind');
    await closeBell(appPage);
    await expect(appPage.getByTestId('status-dot')).toHaveAttribute('data-level', 'warn');
    await expect(appPage.getByTestId('status-dot')).toHaveAttribute('data-trading', 'lagging');
  });

  test('an unreachable node says so with what to do, never "checking..." for ever', async ({ appPage }) => {
    await appPage.route('**/node/**', (route) => route.abort());
    await appPage.goto('/#/market');
    await expect(appPage.getByTestId('status-dot')).toHaveAttribute('data-node-level', 'bad');
    await expect(appPage.getByTestId('status-dot')).toHaveAttribute('data-level', 'bad');
    await expect(appPage.getByTestId('status-dot')).toHaveAttribute('title', /Node: unreachable/);
    // A node URL is set (the mock): the entry names it and sends the user to Settings.
    const banner = await statusEntry(appPage, 'banner-node');
    await expect(banner).toContainText('cannot be reached');
    await expect(banner).toContainText('Check the node URL in Settings');
    await expect(appPage.getByTestId('token-list-view')).toBeVisible();
  });

  test('an unreachable indexer degrades the page instead of blanking it', async ({ appPage }) => {
    await appPage.route('**/v1/**', (route) => route.abort());
    await appPage.goto('/#/market');
    await expect(await statusEntry(appPage, 'banner-indexer')).toContainText('cannot be reached');
    await closeBell(appPage);
    await expect(appPage.getByTestId('token-list-view')).toBeVisible();
    await expect(appPage.getByTestId('token-list-error')).toBeVisible();
    await expect(appPage.getByTestId('status-dot')).toHaveAttribute('data-indexer-code', 'unreachable');
  });
});
