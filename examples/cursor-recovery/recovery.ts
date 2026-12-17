import { setTimeout as delay } from "node:timers/promises";

import type { Client, ContextHeaderValue, RspcError } from "@rspc/client";

import type { Counter, Procedures, ResumeError } from "./bindings";

type Apply = (counter: Readonly<Counter>, signal: AbortSignal) => Promise<void>;
type End = "done" | "overflow" | RspcError<ResumeError>;

// One owner per viewer and room. Dispose it on an identity change.
// Only this application knows how to replace a snapshot and handle duplicates.
export function counterFeed(
  client: Client<Procedures>,
  room: string,
  auth: ContextHeaderValue<"auth">,
) {
  const key = ["watch", room, auth.id] as const;
  const context = { auth };
  let current: Readonly<Counter> | undefined;
  let following = false;

  async function watchOnce(after: string, signal: AbortSignal, apply: Apply) {
    // subscribe() doesn't await callbacks. Bound the queue and drain it
    // serially before interpreting EOF, including EOF during an apply.
    const pending: Counter[] = [];
    let end: End | undefined;
    let wake = Promise.withResolvers<void>();
    function finish(reason: End) {
      end = reason;
      wake.resolve();
    }
    const subscription = client.watch.subscribe(
      { room, after },
      {
        context,
        signal,
        onData(event) {
          if (pending.length === 8) {
            subscription.unsubscribe();
            finish("overflow");
            return;
          }
          pending.push(event);
          wake.resolve();
        },
        onComplete: () => finish("done"),
        onError: finish,
      },
    );
    const abort = () => wake.resolve();
    signal.addEventListener("abort", abort);
    try {
      while (!signal.aborted) {
        const event = pending.shift();
        if (event) {
          // Absolute, monotone values make replay idempotent.
          if (current && event.value <= current.value) continue;
          await apply(event, signal);
          if (!signal.aborted) current = event;
        } else if (end) {
          return end;
        } else {
          await wake.promise;
          wake = Promise.withResolvers<void>();
        }
      }
      return "done";
    } finally {
      signal.removeEventListener("abort", abort);
      if (end !== "overflow") subscription.unsubscribe();
    }
  }

  async function follow(signal: AbortSignal, apply: Apply, onRetry?: (ms: number) => void) {
    if (following) throw new Error("Already following this counter");
    following = true;
    let retries = 0;
    try {
      while (!signal.aborted) {
        if (!current) {
          const snapshot = await client.snapshot.query(room, {
            context,
            signal,
          });
          signal.throwIfAborted();
          await apply(snapshot, signal);
          signal.throwIfAborted();
          current = snapshot;
        }

        const previous = current;
        const end = await watchOnce(previous.cursor, signal, apply);
        if (end === "done" || signal.aborted) return;
        if (previous !== current) retries = 0;
        if (end !== "overflow") {
          if (end.kind === "domain" && end.error === "Expired") {
            current = undefined;
          } else if (end.kind !== "transport" || !end.reconnectable) {
            throw end;
          }
        }

        const ms = Math.min(50 * 2 ** retries++, 2000);
        onRetry?.(ms);
        await delay(ms, undefined, { signal });
      }
    } catch (error) {
      if (!signal.aborted) throw error;
    } finally {
      following = false;
    }
  }

  return {
    key,
    get current() {
      return current;
    },
    follow,
  };
}
