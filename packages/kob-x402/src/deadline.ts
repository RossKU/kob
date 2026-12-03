// The deadline of one HTTP request, enforced by the SDK's own timer. It bounds both the wait for
// the response and the read of its body, measured from the start of the request. The signal
// passed to fetch still aborts a transport that honours it, which frees its socket. The timer ends
// the request also when the transport ignores the signal.
//
// A deadline rejects with the error an aborted fetch gives. That is a `DOMException` named
// `TimeoutError` for the timeout, and the caller's `signal.reason` for the caller's signal. A
// timer exists only while one wait is pending and is cleared when that wait settles. So it keeps
// the process alive until the deadline at most, and no request leaves one behind.

const TIMEOUT_MESSAGE = 'The operation was aborted due to timeout';

// The longest delay a timer takes: a longer one fires at once. A deadline further away is this far
// away.
const MAX_TIMER_MS = 2 ** 31 - 1;

export interface Deadline {
  /** The signal to pass to fetch: the timeout, combined with the caller's signal when given. */
  readonly signal: AbortSignal;
  /** Settles as `pending`, or rejects first when the deadline passes or the caller aborts. */
  race<T>(pending: Promise<T>): Promise<T>;
  /** One `reader.read()` under the deadline. At the deadline it cancels the reader and rejects. */
  read<R>(reader: ReadableStreamDefaultReader<R>): ReturnType<ReadableStreamDefaultReader<R>['read']>;
}

/** A deadline `requested` ms from now, at most `MAX_TIMER_MS`. `AbortSignal.timeout` validates it and throws as it does. */
export function startDeadline(requested: number, callerSignal?: AbortSignal | null): Deadline {
  const ms = Math.min(requested, MAX_TIMER_MS);
  const timeout = AbortSignal.timeout(ms);
  const at = performance.now() + ms;
  const caller = callerSignal ?? undefined;
  const signal = caller ? AbortSignal.any([caller, timeout]) : timeout;

  const race = <T>(pending: Promise<T>, onExpire?: () => void): Promise<T> =>
    new Promise<T>((resolve, reject) => {
      let settled = false;
      let timer: ReturnType<typeof setTimeout> | undefined;
      const finish = (): boolean => {
        if (settled) return false;
        settled = true;
        if (timer !== undefined) clearTimeout(timer);
        caller?.removeEventListener('abort', onAbort);
        return true;
      };
      const expire = (reason: unknown): void => {
        if (!finish()) return;
        onExpire?.();
        reject(reason);
      };
      const onAbort = (): void => expire(caller?.reason);
      // Handlers are attached before anything can expire, so a late rejection of `pending` is
      // never unhandled.
      Promise.resolve(pending).then(
        (value) => {
          if (finish()) resolve(value);
        },
        (error: unknown) => {
          if (finish()) reject(error);
        },
      );
      if (caller?.aborted) return expire(caller.reason);
      caller?.addEventListener('abort', onAbort, { once: true });
      timer = setTimeout(() => expire(new DOMException(TIMEOUT_MESSAGE, 'TimeoutError')), Math.max(0, at - performance.now()));
    });

  return {
    signal,
    race: (pending) => race(pending),
    read: (reader) =>
      race(reader.read(), () => {
        // A stream that fails to cancel is abandoned all the same.
        try {
          reader.cancel().catch(() => undefined);
        } catch {
          // Ignored for the same reason.
        }
      }),
  };
}

/** The whole body as UTF-8 text, as `Response.text()` decodes it, read under `deadline`. */
export async function readBodyText(res: Response, deadline: Deadline): Promise<string> {
  if (!res.body) return '';
  const reader = res.body.getReader();
  const chunks: Uint8Array[] = [];
  for (;;) {
    const { done, value } = await deadline.read(reader);
    if (done) break;
    chunks.push(value);
  }
  return new TextDecoder().decode(Buffer.concat(chunks));
}
