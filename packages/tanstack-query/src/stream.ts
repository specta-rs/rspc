import { RspcTransportError, type Unsubscribable } from "@rspc/client";

// A single transport callback can deliver a burst before the consumer resumes.
const MAX_BUFFERED_ITEMS = 1024;

export function subscriptionToAsyncIterable<T>(
	start: (handlers: {
		onData: (value: T) => void;
		onError: (error: unknown) => void;
		onComplete: () => void;
	}) => Unsubscribable,
	signal?: AbortSignal,
): AsyncIterable<T> {
	return {
		[Symbol.asyncIterator](): AsyncIterator<T> {
			const queue: T[] = [];
			const readers: {
				resolve: (value: IteratorResult<T>) => void;
				reject: (error: unknown) => void;
			}[] = [];
			const done = { done: true, value: undefined } as const;
			let closed = false;
			let failure: { error: unknown } | undefined;
			let sub: Unsubscribable | undefined;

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
				sub?.unsubscribe();
			}

			function cancel() {
				queue.length = 0;
				failure = undefined;
				finish();
			}

			if (signal?.aborted) cancel();
			else {
				sub = start({
					onData(value) {
						if (closed) return;
						const reader = readers.shift();
						if (reader) reader.resolve({ value, done: false });
						else if (queue.length < MAX_BUFFERED_ITEMS) queue.push(value);
						else {
							queue.length = 0;
							finish({
								error: new RspcTransportError(
									"rspc subscription buffer overflow",
								),
							});
						}
					},
					onComplete: () => finish(),
					onError: (error) => finish({ error }),
				});
				// A synchronous producer may have terminated before returning its handle.
				if (closed) sub.unsubscribe();
				else if (signal?.aborted) cancel();
				else signal?.addEventListener("abort", cancel, { once: true });
			}
			return {
				async next() {
					if (signal?.aborted) cancel();
					if (queue.length) return { value: queue.shift() as T, done: false };
					if (failure) {
						const { error } = failure;
						failure = undefined;
						throw error;
					}
					if (closed) return done;
					return new Promise<IteratorResult<T>>((resolve, reject) =>
						readers.push({ resolve, reject }),
					);
				},
				async return() {
					cancel();
					return done;
				},
			};
		},
	};
}
