// KOB's own genesis check and kascov's remark.
//
// The market list shows a token that kascov.io marks verified with the chip "Verified by kascov"
// (third party, labelled; the list asks for nothing more).
//
// A token page checks the genesis itself, once, with the real kob-wasm rules.
// The input is the creation bytes of real tokens (src/testing/genesis-chain.json: kascov.io's
// per-token file and the Kaspa REST explorer, both mocked here).
// The result is one of:
// - "Genesis verified" (KOB's own fact, replacing the chip).
// - "Genesis check failed" (a warning, even though kascov says verified).
// - No status chip at all, whatever the result (a pass, kascov's remark, a check that could not
//   run). A normal token shows none. All of it, with the reason, is in the "Status and checks"
//   section of the token's details.
//
// The one "High risk" chip with its reason shows when the check found a problem.
// Desktop and a 375 px phone.
import { readFileSync } from 'node:fs';
import type { Page } from '@playwright/test';
import { expect, test } from '../fixtures';
import { listExkcc } from '../helpers/env';
import { horizontalOverflow } from '../helpers/i18n';
import { mockExplorer, mockKascov, programHash } from '../helpers/kascov';
import { kozmicRecording } from '../../src/testing/kozmic-chain';
import { kusdtRecording } from '../../src/testing/kusdt-chain';

test.use({ autoOpen: false });

interface Recorded {
  name: string;
  covenantId: string;
  ticker: string | null;
  kascov: { genesis_txid: string; utxos: { value: number }[] };
  explorerTx: unknown;
}
const chain = JSON.parse(readFileSync(new URL('../../src/testing/genesis-chain.json', import.meta.url), 'utf8')) as { cases: Recorded[] };
/** Opens the "Status and checks" section of the token page and returns the line of a fact in it. */
async function status(page: Page, fact: string) {
  const section = page.getByTestId('token-status-details');
  await expect(section).toBeVisible();
  if (!(await section.getByTestId('token-status-list').isVisible())) await section.getByRole('button').first().click();
  return section.getByTestId(`status-fact-${fact}`);
}
const rec = (name: string): Recorded => chain.cases.find((c) => c.name === name)!;
const BRW = rec('brw'); // testnet-10, one holder output, a KCC-23 declaration
const KQA = rec('kqa-publicmint-seed'); // testnet-10, a public minter (allowance 100000) and an unspent TokenSeed
const KUSDT = rec('kusdt-contaminated'); // testnet-10, a hidden output
const DAWDAW = rec('dawdaw-unspent-curve'); // testnet-10, an unspent launchpad curve cell nobody revealed
const PM = programHash('KCC20PublicMint');

const VIEWPORTS = [
  { name: 'desktop 1280x800', width: 1280, height: 800 },
  { name: 'phone 375 px', width: 375, height: 812 },
] as const;

const files = (...cases: Recorded[]): Record<string, unknown> => Object.fromEntries(cases.map((c) => [c.covenantId, c.kascov]));
const listed = (c: Recorded, status = 'verified') => ({ covenant_id: c.covenantId, claimed_ticker: c.ticker ?? 'TKN', claimed_name: `${c.ticker} token`, program: PM, status });

async function open(page: Page, route: string, o: { tokens: ReturnType<typeof listed>[]; files?: Record<string, unknown>; txs?: Record<string, unknown> }) {
  await listExkcc(page);
  const kascov = await mockKascov(page, { tokens: o.tokens, files: o.files ?? {} });
  const explorer = await mockExplorer(page, { txs: o.txs ?? {} });
  await page.goto(`/#${route}`);
  return { kascov, explorer };
}

for (const vp of VIEWPORTS) {
  test.describe(vp.name, () => {
    test.use({ viewport: { width: vp.width, height: vp.height } });

    test('the list: no status chip for a token kascov marks verified or for any other (the legend explains the facts); no extra request', async ({ appPage: page }) => {
      const { kascov, explorer } = await open(page, '/market', { tokens: [listed(BRW, 'verified'), listed(KQA, 'unvalidated')] });
      for (const t of [BRW, KQA]) {
        const row = page.getByTestId(`token-row-${t.covenantId}`);
        await expect(row).toBeVisible();
        await expect(row.locator('[data-testid^="token-fact-"]')).toHaveCount(0);
        await expect(row).not.toContainText(/Genesis not verified|Verified by kascov/);
      }
      // The legend explains both.
      await page.getByTestId('legend-toggle').click();
      await page.getByTestId('legend-badges').locator('summary').click();
      await expect(page.getByTestId('legend-fact-genesis_kascov')).toContainText('Verified by kascov');
      await expect(page.getByTestId('legend-fact-genesis_verified')).toContainText('KOB checked this token');
      await expect(page.getByTestId('legend-fact-genesis_failed')).toContainText('failed');
      // The list makes no request for a token's file and none to an explorer.
      expect(kascov.fileRequests).toEqual([]);
      expect(explorer.requests).toEqual([]);
      expect(await horizontalOverflow(page)).toBe(0);
    });

    test('the page checks the genesis itself, once: "Genesis verified" (KOB\'s own fact) replaces the chip, and says what it means', async ({ appPage: page }) => {
      const { kascov, explorer } = await open(page, `/market/${BRW.covenantId}`, { tokens: [listed(BRW)], files: files(BRW) });
      const header = page.getByTestId('token-header');
      // No chip in the header, whatever the result. The pass and what it means are in the details.
      await expect(header.locator('[data-testid^="token-fact-"]')).toHaveCount(0);
      await expect(header.getByTestId('genesis-failed-warning')).toHaveCount(0);
      const line = await status(page, 'genesis_verified');
      await expect(line).toContainText('Genesis verified');
      await expect(line).toContainText(/KOB checked this token's creation itself/);
      await expect(page.getByTestId('status-fact-genesis_kascov')).toHaveCount(0);
      await expect(page.getByTestId('status-fact-genesis_unverified')).toHaveCount(0);
      // One token file, no explorer (kascov's file carried everything the check needs).
      expect(kascov.fileRequests).toEqual([BRW.covenantId]);
      expect(explorer.requests).toEqual([]);
      expect(await horizontalOverflow(page)).toBe(0);
    });

    test('a public mint token: "verified" does not read as a fixed supply, the allowance is said (in the details)', async ({ appPage: page }) => {
      await open(page, `/market/${KQA.covenantId}`, { tokens: [listed(KQA)], files: files(KQA) });
      const header = page.getByTestId('token-header');
      await expect(header.locator('[data-testid^="token-fact-"]')).toHaveCount(0);
      await expect(await status(page, 'genesis_verified')).toContainText('Genesis verified');
      // Its genesis minter has been spent since: some of the allowance may be minted, so it is "up
      // to".
      const allowance = page.getByTestId('status-fact-mint_allowance');
      await expect(allowance).toContainText('Mint left: up to');
      await expect(allowance).toContainText(/does not mean a fixed supply/);
      await expect(allowance).toContainText(/has not traced how much is left/);
      expect(await horizontalOverflow(page)).toBe(0);
    });

    test('data that does not match the covenant id, shown by the kascov file alone, is not a failure but unavailable', async ({ appPage: page }) => {
      const tampered = JSON.parse(JSON.stringify(BRW.kascov)) as typeof BRW.kascov;
      tampered.utxos[0]!.value += 1;
      await open(page, `/market/${BRW.covenantId}`, { tokens: [listed(BRW, 'verified')], files: { [BRW.covenantId]: tampered } });
      const header = page.getByTestId('token-header');
      // A supplier's file that does not hash to the covenant id, with no explorer to confirm it, is
      // not a verdict.
      // The token is not branded failed for the session, kascov's own chip stays and the check is
      // asked again later.
      await expect(header.getByTestId('token-fact-genesis_failed')).toHaveCount(0);
      await expect(header.getByTestId('genesis-failed-warning')).toHaveCount(0);
      await expect(header.getByTestId('badge-high-risk')).toHaveCount(0);
      await expect(await status(page, 'genesis_kascov')).toContainText('Verified by kascov');
      await expect(page.getByTestId('status-fact-genesis_verified')).toHaveCount(0);
      expect(await horizontalOverflow(page)).toBe(0);
    });

    test('a genesis with an output that is not the token\'s program fails as contaminated, whatever kascov says', async ({ appPage: page }) => {
      await open(page, `/market/${KUSDT.covenantId}`, { tokens: [listed(KUSDT, 'verified')], files: files(KUSDT) });
      const header = page.getByTestId('token-header');
      // The one High risk chip (the failed check is its reason, opened on a tap). The banner stays.
      await expect(header.getByTestId('badge-high-risk')).toHaveAttribute('data-reasons', 'genesis_failed');
      await expect(header.getByTestId('token-fact-genesis_failed')).toHaveCount(0);
      await header.getByTestId('high-risk-toggle').click();
      await expect(page.getByTestId('high-risk-reasons')).toContainText('not an instance of its token program');
      await expect(header.getByTestId('genesis-failed-warning')).toContainText('not an instance of its token program');
      await expect(header.getByTestId('token-fact-genesis_verified')).toHaveCount(0);
    });

    test('a federated-bridge token (kUSDT): the Issuance row names the bridge, the custody note is folded and asserts no backing, the minter is High risk', async ({ appPage: page }) => {
      const k = kusdtRecording();
      const entry = { covenant_id: k.covenantId, claimed_ticker: k.ticker, claimed_name: k.ticker, program: PM, status: 'unvalidated' };
      await open(page, `/market/${k.covenantId}`, { tokens: [entry], files: { [k.covenantId]: k.kascov }, txs: { [k.genesisTxid]: k.explorerTx } });
      const header = page.getByTestId('token-header');
      await expect(await status(page, 'genesis_verified')).toContainText('Genesis verified');
      await expect(page.getByTestId('token-verification')).toHaveText('checked from its genesis');
      // The issuance, from the genesis check (the pinned BridgeMint), with where its description
      // comes from.
      const issuance = page.getByTestId('token-issuance');
      await expect(issuance).toContainText('Federated bridge (BridgeMint)');
      await expect(page.getByTestId('token-issuance-source')).toHaveText('per issuer docs; signers not verified by KOB');
      // The custody note: folded until tapped.
      const note = page.getByTestId('token-bridge-note');
      await expect(note).toBeVisible();
      await expect(note.getByTestId('token-bridge-note-text')).toBeHidden();
      await note.getByRole('button', { name: 'Bridge custody' }).click();
      await expect(note.getByTestId('token-bridge-note-text')).toContainText('KOB has not verified the bridge, its signers or that vault');
      await expect(note.getByTestId('token-bridge-note-text')).toContainText('can be lost');
      await expect(note.getByTestId('token-bridge-note-text')).toContainText('anyone can deploy the same program');
      // What the minter's state names, unchecked, for a holder to compare with the issuer's values.
      await expect(note.getByTestId('token-bridge-signer-set')).toHaveAttribute('data-value', 'b563c26ffc9f94f977e9d580f02a0b8501c023a8455f2f35b74e79f8df3c0301');
      await expect(note.getByTestId('token-bridge-guardian')).toHaveAttribute('data-value', '3c4c0ef3d985fb93ebdb30c5dd8ff8d6ffffa1e411565a21cc33aa2365a89566');
      await expect(note.getByTestId('token-bridge-covenant')).toHaveCount(0);
      // A bridge's minter mints what whoever controls the bridge decides: High risk, and the mint
      // reason says it is a bridge minter (audit 2026-11-23 A3-1).
      await expect(page.getByTestId('status-fact-mint_allowance')).toHaveCount(0); // said as the High risk reason
      await expect(header.getByTestId('badge-high-risk')).toHaveAttribute('data-reasons', 'mint_unbounded');
      await expect(page.getByTestId('token-status-details')).toContainText('this token a bridge minter');
      expect(await horizontalOverflow(page)).toBe(0);
    });

    test('a ZK-bridge token (kzUSDC, mainnet bytes): the Issuance row names the ZK bridge and says KOB does not verify it, the note names the bridge covenant', async ({ appPage: page }) => {
      const k = kozmicRecording('kzusdc');
      const entry = { covenant_id: k.covenantId, claimed_ticker: k.ticker, claimed_name: k.ticker, program: PM, status: 'unvalidated' };
      await open(page, `/market/${k.covenantId}`, { tokens: [entry], files: { [k.covenantId]: k.kascov } });
      const header = page.getByTestId('token-header');
      await expect(await status(page, 'genesis_verified')).toContainText('Genesis verified');
      await expect(header.getByTestId('genesis-failed-warning')).toHaveCount(0);
      await expect(page.getByTestId('token-issuance')).toContainText('ZK bridge (Kozmic BridgeMint)');
      await expect(page.getByTestId('token-issuance-source')).toHaveText('per issuer docs; bridge not verified by KOB');
      const note = page.getByTestId('token-bridge-note');
      await note.getByRole('button', { name: 'Bridge custody' }).click();
      await expect(note.getByTestId('token-bridge-note-text')).toContainText('Minted by Kozmic BridgeMint (ZK bridge)');
      await expect(note.getByTestId('token-bridge-note-text')).toContainText('not verified by KOB');
      await expect(note.getByTestId('token-bridge-covenant')).toHaveAttribute('data-value', k.bridgeCovenantId);
      await expect(note.getByTestId('token-bridge-signer-set')).toHaveCount(0);
      await expect(page.getByTestId('status-fact-mint_allowance')).toHaveCount(0); // said as the High risk reason
      await expect(page.getByTestId('token-status-details')).toContainText('this token a bridge minter');
      await expect(header.getByTestId('badge-high-risk')).toHaveAttribute('data-reasons', 'mint_unbounded');
      expect(await horizontalOverflow(page)).toBe(0);
    });

    test('a token whose genesis holds no bridge has no Issuance row and no custody note', async ({ appPage: page }) => {
      await open(page, `/market/${KQA.covenantId}`, { tokens: [listed(KQA)], files: files(KQA) });
      await expect(await status(page, 'genesis_verified')).toContainText('Genesis verified');
      await expect(page.getByTestId('token-issuance')).toHaveCount(0);
      await expect(page.getByTestId('token-bridge-note')).toHaveCount(0);
    });

    test('the history is not available: the token stays "Genesis not verified" with the reason (kascov\'s chip stays as it was, with the reason in its tooltip)', async ({ appPage: page }) => {
      // Kascov does not say verified: no chip in the header ...
      await open(page, `/market/${BRW.covenantId}`, { tokens: [listed(BRW, 'unvalidated')], files: {} });
      const header = page.getByTestId('token-header');
      await expect(page.getByTestId('token-page')).toBeVisible();
      await expect(header.getByTestId('token-fact-genesis_unverified')).toHaveCount(0);
      await expect(header).not.toContainText('Genesis not verified');
      await expect(header.getByTestId('badge-high-risk')).toHaveCount(0);
      // ... and its explanation, with the reason, one tap away in the token's details.
      await page.getByTestId('token-status-details').getByRole('button').first().click();
      const status = page.getByTestId('status-fact-genesis_unverified');
      await expect(status).toContainText('Genesis not verified: history not available');
      await expect(status).toContainText(/KOB tried to check it and could not/);
      await expect(header.getByTestId('token-fact-genesis_verified')).toHaveCount(0);
      await expect(header.getByTestId('genesis-failed-warning')).toHaveCount(0);
      expect(await horizontalOverflow(page)).toBe(0);
    });

    test('an unspent curve cell nobody revealed: unavailable, the remark of kascov stays in the details and nothing is claimed', async ({ appPage: page }) => {
      await open(page, `/market/${DAWDAW.covenantId}`, { tokens: [listed(DAWDAW, 'verified')], files: files(DAWDAW), txs: { [DAWDAW.kascov.genesis_txid]: DAWDAW.explorerTx } });
      const header = page.getByTestId('token-header');
      const line = await status(page, 'genesis_kascov');
      await expect(line).toContainText('Verified by kascov');
      await expect(line).toContainText(/KOB tried to check it and could not/);
      await expect(page.getByTestId('status-fact-genesis_verified')).toHaveCount(0);
      await expect(header.getByTestId('badge-high-risk')).toHaveCount(0);
    });

    test('kascov\'s file is unreachable: "Genesis not verified: sources unreachable", and the page is otherwise as before', async ({ appPage: page }) => {
      await open(page, `/market/${KQA.covenantId}`, { tokens: [listed(KQA, 'unvalidated')], files: { [KQA.covenantId]: 'down' } });
      const header = page.getByTestId('token-header');
      await expect(page.getByTestId('token-page')).toBeVisible();
      await expect(header.getByTestId('token-fact-genesis_unverified')).toHaveCount(0);
      await page.getByTestId('token-status-details').getByRole('button').first().click();
      await expect(page.getByTestId('status-fact-genesis_unverified')).toContainText('Genesis not verified: sources unreachable');
    });
  });
}
