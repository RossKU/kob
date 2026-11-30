// The signing paths of every wallet the app supports (KasWare is the default of the other specs),
// and every way signing can end without an accepted order: a wallet that declines, a wallet that
// signs the wrong thing, a network mismatch, a node that refuses the transaction. Wallet popups are
// blind to token semantics, so the failure modes are what protects the user: none of them may
// broadcast anything.
import { test, expect } from '../fixtures';
import { disconnectWallet, fund, openMarket, gotoOrders } from '../helpers/env';
import { runFlow, seedOrders } from '../helpers/orders';
import { clickPlace, expectStopped, expectWalletSigned, fillFields, pickType, placeOrder, placedBy, waitReviewable, waitSubmitted } from '../helpers/ticket';

test.use({ autoOpen: false });

async function sellTicket(page: import('@playwright/test').Page, reviewable = true): Promise<void> {
  await pickType(page, 'limit', 'sell');
  await fillFields(page, { amount: '2', price: '0.027' });
  if (reviewable) await waitReviewable(page);
}

test.describe('Kaspire', () => {
  test.use({ walletId: 'kaspire' });

  test('a placement and its cancel are signed through Kaspire with per-input scripts and accepted', async ({ appPage: page, mock, wallet }) => {
    await fund(mock);
    await openMarket(page, mock, { wallet: 'kaspire' });
    await expect(page.getByTestId('wallet-kind')).toHaveAttribute('title', 'Connected with: Kaspire');
    await sellTicket(page);
    const placed = await placeOrder(page, mock);
    await expectWalletSigned(wallet!, placed);
    const [call] = await wallet!.calls();
    // the token input is a covenant (P2SH) input: Kaspire needs its redeem script and how to
    // assemble the signature script
    expect(call!.scripts, 'per-input scripts').not.toBeNull();
    expect(call!.scripts!.length).toBeGreaterThan(0);
    for (const s of call!.scripts!) {
      expect(typeof s.scriptHex).toBe('string');
      expect(call!.inputs).toContain(s.inputIndex);
      expect(s.signatureScript.mode, 'a KCC-20 leader witness needs the encoder that lives in kob-wasm').toBe('wrap-signature');
    }
    const id = placed.views[0].covenant_id;
    expect(placed.views[0].contract).toBe('KobAsk');

    // cancel it: the only argument of `cancel` is the signature, so Kaspire can assemble the whole
    // script (ordered-args)
    await gotoOrders(page);
    await page.getByTestId(`order-cancel-${id}`).click();
    const [step] = await runFlow(page, mock, wallet, { steps: 1 });
    expect(step!.submission.closed).toEqual([{ covenantId: id, entry: 'cancel', status: 'cancelled' }]);
    const calls = await wallet!.calls();
    expect(calls).toHaveLength(2);
    const cancelScripts = calls[1]!.scripts!;
    expect(cancelScripts.length).toBeGreaterThan(0);
    for (const sc of cancelScripts) {
      expect(['wrap-signature', 'ordered-args']).toContain(sc.signatureScript.mode);
      expect(call!.inputs.length).toBeGreaterThan(0);
    }
    expect((await mock.order(id)).status).toBe('cancelled');
  });

  test('a Kaspire that ignores the scripts argument answers with bare signatures: the app assembles the script itself and the tx is still accepted', async ({ appPage: page, mock, wallet }) => {
    await fund(mock);
    await openMarket(page, mock, { wallet: 'kaspire' });
    await sellTicket(page);
    await wallet!.configure({ dropScripts: true });
    const placed = await placeOrder(page, mock);
    await expectWalletSigned(wallet!, placed);
    // the wallet was asked with scripts but answered without assembling them: only its signatures
    // were used
    const [call] = await wallet!.calls();
    expect(call!.scripts).not.toBeNull();
  });
});

test.describe('Kastle (behind the feature flag)', () => {
  test.use({ walletId: 'kastle' });

  test('a limit sell is signed with the scripts argument and the network id and accepted', async ({ appPage: page, mock, wallet }) => {
    await fund(mock);
    await openMarket(page, mock, { wallet: 'kastle' });
    await expect(page.getByTestId('wallet-kind')).toHaveAttribute('title', 'Connected with: Kastle');
    await sellTicket(page);
    const placed = await placeOrder(page, mock);
    await expectWalletSigned(wallet!, placed);
    const [call] = await wallet!.calls();
    expect(call!.network).toMatch(/testnet/);
    expect(call!.scripts, 'Kastle leaves P2SH inputs unsigned without scripts').not.toBeNull();
    expect(call!.scripts!.length).toBeGreaterThan(0);
    expect(placed.views[0].contract).toBe('KobAsk');
    expect(placed.views[0].status).toBe('open');
  });

  test('a limit buy (no token input, only KAS coins) is signed as well', async ({ appPage: page, mock, wallet }) => {
    await fund(mock);
    await openMarket(page, mock, { wallet: 'kastle' });
    await pickType(page, 'limit', 'buy');
    await fillFields(page, { amount: '2', price: '0.0245' });
    const placed = await placeOrder(page, mock);
    await expectWalletSigned(wallet!, placed);
    expect(placed.views[0].contract).toBe('KobBid');
  });

  test('a wallet that declines is a neutral outcome: nothing is signed or sent, and the same ticket can try again', async ({ appPage: page, mock, wallet }) => {
    await fund(mock);
    await openMarket(page, mock, { wallet: 'kastle' });
    await sellTicket(page);
    await wallet!.configure({ approve: false, rejectMessage: 'User rejected the request' });
    await clickPlace(page);
    await expectStopped(page, 'rejected');
    expect((await wallet!.calls()).at(-1)!.status).toBe('rejected');
    expect(await mock.submitted(false)).toHaveLength(0);
    await wallet!.configure({ approve: true });
    await clickPlace(page);
    await waitSubmitted(page);
    expect(await mock.submitted(false)).toHaveLength(1);
  });
});

test.describe('Kastle: the one-time covenant-signing check (C5-10)', () => {
  test.use({ walletId: 'kastle', covenantChecked: false });

  test('before the first order Kastle signs a test cancel (never sent); once it passes, ordering is enabled and remembered', async ({ appPage: page, mock, wallet }) => {
    await fund(mock);
    await openMarket(page, mock, { wallet: 'kastle' });
    await sellTicket(page, false);
    await expect(page.getByTestId('order-covenant-check')).toBeVisible();
    await expect(page.getByTestId('order-place')).toBeDisabled();
    await page.getByTestId('order-covenant-check-run').click();
    await expect(page.getByTestId('order-covenant-check')).toHaveCount(0);
    const [probe] = await wallet!.calls();
    expect(probe!.scripts!.length).toBeGreaterThan(0);
    expect(await mock.submitted(false)).toHaveLength(0);
    await expect(page.getByTestId('order-place')).toBeEnabled();
    await page.reload();
    await openMarket(page, mock, { wallet: 'kastle' });
    await sellTicket(page);
    await expect(page.getByTestId('order-covenant-check')).toHaveCount(0);
  });

  test('a Kastle build that returns the covenant input unsigned cannot place orders', async ({ appPage: page, mock, wallet }) => {
    await fund(mock);
    await openMarket(page, mock, { wallet: 'kastle' });
    await wallet!.configure({ dropScripts: true }); // issue #353: the covenant input comes back unsigned
    await sellTicket(page, false);
    await page.getByTestId('order-covenant-check-run').click();
    await expect(page.getByTestId('order-covenant-unsupported')).toBeVisible();
    await expect(page.getByTestId('order-place')).toBeDisabled();
  });
});

test.describe('KasWare failure modes', () => {
  test('a wrong signature is caught by finalize: the error is shown and NOTHING is broadcast', async ({ appPage: page, mock, wallet }) => {
    await fund(mock);
    await openMarket(page, mock);
    await sellTicket(page);
    await wallet!.configure({ wrongSignature: true });
    await clickPlace(page);
    const read = await expectStopped(page, 'failed');
    expect(read.text).toMatch(/signature/i);
    expect((await wallet!.calls()).at(-1)!.status).toBe('signed'); // the wallet did answer: the answer was wrong
    expect(await mock.submitted(false)).toHaveLength(0);
    // a good wallet answer on the retry goes through
    await wallet!.configure({ wrongSignature: false });
    await clickPlace(page);
    await waitSubmitted(page);
    expect(await mock.submitted(false)).toHaveLength(1);
  });

  test('a node that refuses the transaction shows its reason; the ticket stays ready and the retry is accepted', async ({ appPage: page, mock }) => {
    await fund(mock);
    await openMarket(page, mock);
    await sellTicket(page);
    await mock.failNextSubmit('mock: injected submit failure');
    await clickPlace(page);
    await expectStopped(page, 'failed');
    await expect(page.getByTestId('toast-error')).toContainText('injected submit failure'); // the node's own words, in the red toast
    expect(await mock.submitted(false)).toHaveLength(0);
    await expect(page.getByTestId('order-place')).toBeEnabled();
    await clickPlace(page);
    await waitSubmitted(page);
    expect(await mock.submitted(false)).toHaveLength(1);
  });

  test('a refusal that says the transaction itself is stale (fee, inputs): the retry plans a new transaction from fresh data', async ({ appPage: page, mock }) => {
    await fund(mock);
    await openMarket(page, mock);
    await sellTicket(page);
    await mock.failNextSubmit('mock: transaction is spent by another transaction (double spend)');
    await clickPlace(page);
    await expectStopped(page, 'failed', { code: 'double-spend' });
    expect(await mock.submitted(false)).toHaveLength(0);
    // every click plans again: the stale transaction is never sent a second time
    await clickPlace(page);
    const placed = await placedBy(mock, await waitSubmitted(page));
    expect(placed.views[0].contract).toBe('KobAsk');
    expect(await mock.submitted(false)).toHaveLength(1);
  });
});

test.describe('network mismatch', () => {
  test.use({ walletOptions: { network: 'mainnet', allowNetworkSwitch: false } });

  test('the ticket says which networks differ and the order button stays disabled; cancel is disabled in My orders', async ({ appPage: page, mock }) => {
    await fund(mock);
    const [id] = await seedOrders(mock, [{ side: 'ask', price: 2_700_000, tokens: 2 }]);
    await openMarket(page, mock);
    await expect(page.getByTestId('wallet-network')).toHaveText('mainnet');
    const need = page.getByTestId('order-need-network');
    await expect(need).toBeVisible();
    await expect(need).toContainText('mainnet');
    await expect(need).toContainText('testnet-10');
    await pickType(page, 'limit', 'sell');
    await fillFields(page, { amount: '1', price: '0.027' });
    await expect(page.getByTestId('order-place')).toBeDisabled();
    await gotoOrders(page);
    await expect(page.getByTestId('orders-network-blocked')).toBeVisible();
    await expect(page.getByTestId(`order-cancel-${id}`)).toBeDisabled();
    await expect(page.getByTestId('orders-cancel-all')).toBeDisabled();
    expect(await mock.submitted(false)).toHaveLength(0);
  });
});

test.describe('blocked signing', () => {
  test('the wallet disappears while the ticket is ready: the ticket refuses, nothing is asked of the wallet', async ({ appPage: page, mock, wallet }) => {
    await fund(mock);
    await openMarket(page, mock);
    await sellTicket(page);
    await expect(page.getByTestId('order-place')).toBeEnabled();
    await disconnectWallet(page);
    // no wallet: the ticket's button is Connect wallet, and there is no order button to press
    await expect(page.getByTestId('ticket-connect')).toBeVisible();
    await expect(page.getByTestId('ticket-connect')).toHaveText('Connect wallet');
    await expect(page.getByTestId('order-place')).toHaveCount(0);
    expect(await wallet!.calls()).toHaveLength(0);
    expect(await mock.submitted(false)).toHaveLength(0);
  });
});
