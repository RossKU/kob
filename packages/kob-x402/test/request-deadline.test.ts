// The SDK's own request deadline against a transport that ignores the abort signal. Each fetch
// here either never answers or answers with a body that never ends, and neither reacts to abort.
// Without the SDK's timer such a call never settles. The test then fails as cancelled when nothing
// keeps the event loop alive, and by the per-test timeout otherwise.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { KobX402Client } from '../src/client.ts';
import { KobX402Error } from '../src/errors.ts';
import { FacilitatorClient } from '../src/facilitator-client.ts';
import { InvoiceClient, fetchInvoice } from '../src/invoice.ts';
import type { FacilitatorRequest } from '../src/types.ts';
import { NETWORK, PAYER, kasUtxo } from './helpers/env.ts';
import { stubWasm } from './helpers/stub-wasm.ts';

const DEADLINE_MS = 40;
const BOUND_MS = 5_000;
const PER_TEST = { timeout: 15_000 };

/** A fetch whose response never comes. */
const neverAnswers = (): { fetch: (url: string, init?: RequestInit) => Promise<Response>; calls: number } => {
  const f = {
    calls: 0,
    fetch: (_url: string, _init?: RequestInit): Promise<Response> => {
      f.calls++;
      return new Promise<Response>(() => undefined);
    },
  };
  return f;
};

/** A fetch whose response delivers one chunk and then stalls, and records the body's cancel. */
const stallsBody = (status: number): { fetch: (url: string, init?: RequestInit) => Promise<Response>; calls: number; cancelled: number } => {
  const f = {
    calls: 0,
    cancelled: 0,
    fetch: async (url: string, _init?: RequestInit): Promise<Response> => {
      f.calls++;
      const body = new ReadableStream<Uint8Array>({
        start(ctrl) {
          ctrl.enqueue(new TextEncoder().encode('{"x402Version":2,'));
        },
        pull() {
          return new Promise<void>(() => undefined);
        },
        cancel() {
          f.cancelled++;
        },
      });
      const r = new Response(body, { status, headers: { 'content-type': 'application/json' } });
      Object.defineProperty(r, 'url', { value: url });
      return r;
    },
  };
  return f;
};

const isTimeout = (e: unknown): boolean => e instanceof DOMException && e.name === 'TimeoutError';

async function timed<T>(p: Promise<T>): Promise<{ error: unknown; ms: number }> {
  const t0 = performance.now();
  const error = await p.then(
    () => assert.fail('the call resolved'),
    (e: unknown) => e,
  );
  return { error, ms: performance.now() - t0 };
}

const payer = (fetch: (url: string, init?: RequestInit) => Promise<Response>, requestTimeoutMs = DEADLINE_MS) =>
  new KobX402Client({
    network: NETWORK,
    payerAddress: PAYER,
    privateKeys: ['01'.repeat(32)],
    wasm: stubWasm(),
    context: { load: async () => ({ utxos: [kasUtxo(0)] }) },
    requestTimeoutMs,
    fetch,
  });

const facReq = (): FacilitatorRequest =>
  ({
    x402Version: 2,
    paymentPayload: { payload: { transaction: '{"id":"' + 'ab'.repeat(32) + '"}', profile: 'standard-native' } },
    paymentRequirements: { network: 'kaspa:testnet-10', amount: '5' },
    requestHash: 'cd'.repeat(32),
  }) as unknown as FacilitatorRequest;

const INVOICE_ID = 'ab'.repeat(32);

test('payer: a merchant whose response never comes is cut off at the deadline', PER_TEST, async () => {
  const f = neverAnswers();
  const { error, ms } = await timed(payer(f.fetch).fetch('https://merchant.example/x'));
  assert.ok(error instanceof KobX402Error && error.code === 'payment_failed', String(error));
  assert.ok(isTimeout(error.cause), String(error.cause));
  assert.ok(ms < BOUND_MS, `${ms} ms`);
});

test('payer: a 402 body that never ends is cut off at the deadline and cancelled', PER_TEST, async () => {
  const f = stallsBody(402);
  const { error, ms } = await timed(payer(f.fetch).fetch('https://merchant.example/x'));
  assert.ok(isTimeout(error), String(error));
  assert.ok(ms < BOUND_MS, `${ms} ms`);
  assert.equal(f.cancelled, 1);
});

test("payer: the caller's signal ends a 402 body that never ends", PER_TEST, async () => {
  const f = stallsBody(402);
  const ctrl = new AbortController();
  const reason = new Error('stopped by the caller');
  setTimeout(() => ctrl.abort(reason), DEADLINE_MS);
  const { error, ms } = await timed(payer(f.fetch, 600_000).fetch('https://merchant.example/x', { signal: ctrl.signal }));
  assert.equal(error, reason);
  assert.ok(ms < BOUND_MS, `${ms} ms`);
  assert.equal(f.cancelled, 1);
});

test('facilitator: a response that never comes is a timeout, retried as a network error', PER_TEST, async () => {
  const f = neverAnswers();
  const c = new FacilitatorClient({ url: 'https://facilitator.example', fetch: f.fetch, timeoutMs: DEADLINE_MS, retries: 1, retryDelayMs: 1 });
  const { error, ms } = await timed(c.supported());
  assert.ok(error instanceof KobX402Error && error.code === 'facilitator', String(error));
  assert.ok(isTimeout(error.cause), String(error.cause));
  assert.equal(f.calls, 2);
  assert.ok(ms < BOUND_MS, `${ms} ms`);
});

test('facilitator: a body that never ends is cut off at the deadline and cancelled', PER_TEST, async () => {
  const f = stallsBody(200);
  const c = new FacilitatorClient({ url: 'https://facilitator.example', fetch: f.fetch, timeoutMs: DEADLINE_MS, retries: 1, retryDelayMs: 1 });
  const { error, ms } = await timed(c.verify(facReq()));
  assert.ok(isTimeout(error), String(error));
  assert.equal(f.calls, 1);
  assert.equal(f.cancelled, 1);
  assert.ok(ms < BOUND_MS, `${ms} ms`);
});

test('invoice client: a response that never comes is cut off at the deadline', PER_TEST, async () => {
  const f = neverAnswers();
  const c = new InvoiceClient({ url: 'https://facilitator.example', fetch: f.fetch, timeoutMs: DEADLINE_MS });
  const { error, ms } = await timed(c.status(INVOICE_ID));
  assert.ok(error instanceof KobX402Error && error.code === 'facilitator', String(error));
  assert.ok(isTimeout(error.cause), String(error.cause));
  assert.ok(ms < BOUND_MS, `${ms} ms`);
});

test('invoice client: a body that never ends is cut off at the deadline and cancelled', PER_TEST, async () => {
  const f = stallsBody(200);
  const c = new InvoiceClient({ url: 'https://facilitator.example', fetch: f.fetch, timeoutMs: DEADLINE_MS });
  const { error, ms } = await timed(c.status(INVOICE_ID));
  assert.ok(isTimeout(error), String(error));
  assert.equal(f.cancelled, 1);
  assert.ok(ms < BOUND_MS, `${ms} ms`);
});

test('fetchInvoice: a response that never comes is cut off at the deadline', PER_TEST, async () => {
  const f = neverAnswers();
  const { error, ms } = await timed(fetchInvoice(`https://facilitator.example/invoices/${INVOICE_ID}`, { nowMs: Date.now(), fetch: f.fetch, timeoutMs: DEADLINE_MS }));
  assert.ok(isTimeout(error), String(error));
  assert.ok(ms < BOUND_MS, `${ms} ms`);
});

test('fetchInvoice: a body that never ends is cut off at the deadline and cancelled', PER_TEST, async () => {
  const f = stallsBody(200);
  const { error, ms } = await timed(fetchInvoice(`https://facilitator.example/invoices/${INVOICE_ID}`, { nowMs: Date.now(), fetch: f.fetch, timeoutMs: DEADLINE_MS }));
  assert.ok(isTimeout(error), String(error));
  assert.equal(f.cancelled, 1);
  assert.ok(ms < BOUND_MS, `${ms} ms`);
});

test('a deadline further away than one timer can wait does not fire at once', PER_TEST, async () => {
  const { startDeadline } = await import('../src/deadline.ts');
  const far = startDeadline(2 ** 31 + 60_000);
  const late = new Promise<string>((resolve) => setTimeout(() => resolve('answered'), 60));
  assert.equal(await far.race(late), 'answered');
  assert.equal(far.signal.aborted, false);
});
