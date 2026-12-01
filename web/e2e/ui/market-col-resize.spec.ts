// The drag handles between the columns of the trading row, and two widths that follow the room.
// On three columns with a fine pointer, a vertical separator at each side of the chart sets the
// width of the order book or of the ticket.
// - The chart has the rest and keeps a least width.
// - The choice is kept over a reload.
// - A double-click or Enter resets it, ArrowLeft / ArrowRight move it 16 px.
// - The book's header (the Order book | Depth switch, the step, the refresh) is one line at every
//   width.
// - The activity log's Wallet column grows until both owners of a fill are whole.
//
// There is no handle on a phone or a two-column window.
// Mock stack, the token page of EXKCC.
import type { Page } from '@playwright/test';
import { expect, test } from '../fixtures';
import { fund, openMarket } from '../helpers/env';

test.use({ autoOpen: false });

const handle = (page: Page, side: 'book' | 'ticket') => page.getByTestId(`market-col-resize-${side}`);
const width = (page: Page, sel: string) => page.locator(sel).first().evaluate((el) => Math.round(el.getBoundingClientRect().width));
const bookW = (page: Page) => width(page, '.mkt-area-book');
const ticketW = (page: Page) => width(page, '.mkt-area-ticket');
const chartW = (page: Page) => width(page, '.mkt-area-chart');

async function open(page: Page, mock: import('../fixtures').MockClient, w: number, h: number): Promise<void> {
  await page.setViewportSize({ width: w, height: h });
  await mock.seedHistory({ hours: 48, trades: 300, seed: 3 });
  await fund(mock);
  await openMarket(page, mock);
  await expect(page.getByTestId('price-chart')).toHaveAttribute('data-state', 'ready');
  await expect.poll(() => page.locator('.mkt-grid').evaluate((el) => (el as HTMLElement).style.getPropertyValue('--tk-fit'))).toMatch(/px$/);
  await page.waitForTimeout(400);
}

async function drag(page: Page, side: 'book' | 'ticket', dx: number): Promise<void> {
  const b = (await handle(page, side).boundingBox())!;
  const x = b.x + b.width / 2;
  const y = b.y + 200;
  await page.mouse.move(x, y);
  await page.mouse.down();
  for (let i = 1; i <= 10; i++) await page.mouse.move(x + (dx * i) / 10, y);
  await page.mouse.up();
}

/** The book's header is one line: the switch, the step and the refresh share a top, inside the card. */
async function expectOneLine(page: Page, label: string): Promise<void> {
  const m = await page.evaluate(() => {
    const box = (q: string) => document.querySelector(q)!.getBoundingClientRect();
    const tabs = box('.book-tabs');
    const step = box('[data-testid="book-group"]');
    const refresh = box('[data-testid="book-refresh"]');
    const card = box('[data-testid="book-section"]');
    return { tabs: tabs.top, step: step.top, refresh: refresh.top, right: refresh.right, card: card.right, stepW: step.width };
  });
  expect(Math.abs(m.step - m.tabs), `${label}: the step is on the line of the switch`).toBeLessThanOrEqual(4);
  expect(Math.abs(m.refresh - m.tabs), `${label}: the refresh is on the line of the switch`).toBeLessThanOrEqual(4);
  expect(m.right, `${label}: the refresh is inside the card`).toBeLessThanOrEqual(m.card);
  expect(m.stepW, `${label}: the step keeps room for its figures`).toBeGreaterThanOrEqual(64);
}

test('1440x900: the handles set the widths of the book and the ticket, the chart has the rest, the widths are kept over a reload, a double-click and Enter reset', async ({ appPage: page, mock }) => {
  await open(page, mock, 1440, 900);
  for (const side of ['book', 'ticket'] as const) {
    await expect(handle(page, side)).toBeVisible();
    await expect(handle(page, side)).toHaveAttribute('role', 'separator');
    await expect(handle(page, side)).toHaveAttribute('aria-orientation', 'vertical');
  }
  expect(await bookW(page)).toBe(320);
  expect(await ticketW(page)).toBe(360);
  const chart0 = await chartW(page);
  await expectOneLine(page, 'default');

  await drag(page, 'book', 100);
  expect(await bookW(page)).toBe(420);
  expect(await chartW(page)).toBe(chart0 - 100);
  await drag(page, 'ticket', -80);
  expect(await ticketW(page)).toBe(440);
  expect(await chartW(page)).toBe(chart0 - 180);
  await expectOneLine(page, 'wider');
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth), 'no sideways scroll').toBe(true);

  await page.reload();
  await expect(page.getByTestId('price-chart')).toHaveAttribute('data-state', 'ready');
  await expect.poll(() => bookW(page)).toBe(420);
  await expect.poll(() => ticketW(page)).toBe(440);

  // The keys: 16 px a step, the book grows to the right and the ticket to the left.
  await handle(page, 'book').focus();
  await page.keyboard.press('ArrowRight');
  await expect.poll(() => bookW(page)).toBe(436);
  await handle(page, 'ticket').focus();
  await page.keyboard.press('ArrowLeft');
  await expect.poll(() => ticketW(page)).toBe(456);

  await handle(page, 'book').dblclick();
  await expect.poll(() => bookW(page)).toBe(320);
  await handle(page, 'ticket').focus();
  await page.keyboard.press('Enter');
  await expect.poll(() => ticketW(page)).toBe(360);
  expect(await chartW(page)).toBe(chart0);
});

test('1280x900: a column stops at its floor and where the chart would be narrower than its least width', async ({ appPage: page, mock }) => {
  await open(page, mock, 1280, 900);
  await drag(page, 'book', -300);
  expect(await bookW(page)).toBe(300);
  await expectOneLine(page, 'the narrowest book');
  await drag(page, 'book', 900);
  expect(await chartW(page)).toBeGreaterThanOrEqual(420);
  await drag(page, 'ticket', -900);
  expect(await chartW(page)).toBeGreaterThanOrEqual(420);
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth), 'no sideways scroll').toBe(true);
});

test('no handle on two columns or a phone; the book header is one line there too', async ({ appPage: page, mock }) => {
  await open(page, mock, 1000, 900);
  await expect(handle(page, 'book')).toHaveCount(0);
  await expect(handle(page, 'ticket')).toHaveCount(0);
  await expectOneLine(page, 'two columns');
  await page.setViewportSize({ width: 360, height: 800 });
  await page.waitForTimeout(300);
  await expectOneLine(page, 'a 360 px phone');
});

test('2560 px: the activity log shows every wallet whole, both owners of a fill too', async ({ appPage: page, mock }) => {
  await open(page, mock, 2560, 1200);
  const list = page.getByTestId('activity-list').first();
  await list.scrollIntoViewIfNeeded();
  await expect.poll(() => list.evaluate((el) => el.querySelectorAll('.act-row:not(.act-skel) > .act-c-who .act-w').length)).toBeGreaterThan(0);
  await expect
    .poll(() => list.evaluate((el) => [...el.querySelectorAll<HTMLElement>('.act-row:not(.act-skel) > .act-c-who .act-w')].filter((w) => w.scrollWidth > w.clientWidth).length))
    .toBe(0);
  const two = await list.evaluate((el) => [...el.querySelectorAll('.act-row:not(.act-skel) > .act-c-who')].filter((c) => c.querySelectorAll('.act-w').length === 2).length);
  expect(two, 'the page has fills with two owners').toBeGreaterThan(0);
});
