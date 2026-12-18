import { RspcTransportError } from "./error";
import type { IterateOptions, SubscriptionIterator, Transport, Unsubscribable } from "./types";

export function subscriptionIterator(
  transport: Pick<Transport, "subscription">,
  path: readonly string[],
  input: unknown,
  { capacity = 1024, ...opts }: IterateOptions = {},
): SubscriptionIterator<unknown> {
  const { signal } = opts;
  if (!Number.isSafeInteger(capacity) || capacity < 1)
    throw new RangeError("rspc subscription capacity must be a positive integer");

  const queue: unknown[] = [];
  const readers: {
    resolve: (value: IteratorResult<unknown, void>) => void;
    reject: (error: unknown) => void;
  }[] = [];
  const done = { done: true, value: undefined } as const;
  let closed = false;
  let failure: { error: unknown } | undefined;
  let sub: Unsubscribable | undefined;
  let resume: (() => void) | undefined;

  function finish(reason?: { error: unknown }) {
    if (closed) return;
    closed = true;
    signal?.removeEventListener("abort", cancel);
    if (reason) {
      const reader = readers.shift();
      if (reader) reader.reject(reason.error);
      else failure = reason;
    }
    for (const reader of readers) reader.resolve(done);
    readers.length = 0;
    resume?.();
    sub?.unsubscribe();
  }

  function cancel() {
    queue.length = 0;
    failure = undefined;
    finish();
  }

  function open() {
    signal?.addEventListener("abort", cancel, { once: true });
    if (!transport.subscription) {
      finish({
        error: new RspcTransportError(
          'This transport does not support subscriptions. Configure `subscriptions: subscriptions()` from "@rspc/client/sse".',
        ),
      });
      return;
    }
    try {
      sub = transport.subscription(path, input, {
        ...opts,
        async waitForDemand() {
          if (!closed && !readers.length)
            await new Promise<void>((resolve) => {
              resume = resolve;
            });
        },
        onData(value) {
          if (closed) return;
          const reader = readers.shift();
          if (reader) reader.resolve({ value, done: false });
          else if (queue.length < capacity) queue.push(value);
          else {
            queue.length = 0;
            finish({
              error: new RspcTransportError("rspc subscription buffer overflow"),
            });
          }
        },
        onComplete: () => finish(),
        onError: (error) => finish({ error }),
      });
    } catch (error) {
      finish({ error });
    }
    // A synchronous producer may have terminated before returning its handle.
    if (closed) sub?.unsubscribe();
  }

  return {
    [Symbol.asyncIterator]() {
      return this;
    },
    next() {
      if (signal?.aborted) cancel();
      if (queue.length) return Promise.resolve({ value: queue.shift(), done: false });
      if (failure) {
        const { error } = failure;
        failure = undefined;
        return Promise.reject(error);
      }
      if (closed) return Promise.resolve(done);
      return new Promise<IteratorResult<unknown, void>>((resolve, reject) => {
        readers.push({ resolve, reject });
        if (!sub) open();
        else {
          resume?.();
          resume = undefined;
        }
      });
    },
    async return() {
      cancel();
      return done;
    },
  };
}
