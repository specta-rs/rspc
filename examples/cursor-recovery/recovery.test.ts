import {
  contextHeader,
  createClient,
  type FetchLike,
  httpTransport,
  RspcTransportError,
} from "@rspc/client";
import { subscriptions } from "@rspc/client/sse";
import { expect, it } from "vitest";

import { setupRustServer } from "../../packages/client/test/rust-server";
import { contextHeaders, type Procedures, type Watch } from "./bindings";
import { counterFeed } from "./recovery";

const server = setupRustServer({ packageName: "example-cursor-recovery" });

function client(fetch?: FetchLike) {
  return createClient<Procedures>({
    contextHeaders,
    transport: httpTransport({ url: server.url, fetch, subscriptions: subscriptions() }),
  });
}

function viewer(id = "ada") {
  let revision = 0;
  return contextHeader("auth", {
    id,
    value: async () => `Bearer ${id}:${++revision}`,
  });
}

function watchInput(target: string): Watch {
  return JSON.parse(new URL(target).searchParams.get("input")!);
}

function sse(body: string) {
  return new Response(body, {
    headers: { "content-type": "text/event-stream" },
  });
}

// Disconnect after delivering the first frame twice and part of the second.
// Don't assume a network chunk ends on an event boundary.
async function interrupt(response: Response) {
  const reader = response.body!.pipeThrough(new TextDecoderStream()).getReader();
  try {
    let text = "";
    while (true) {
      const { value, done } = await reader.read();
      if (done) throw new Error("Missing replay frames");
      text += value;
      const [first, second, rest] = text.split("\n\n");
      if (first && second && rest !== undefined) {
        return sse(`${first}\n\n${first}\n\n${second.slice(0, -4)}`);
      }
    }
  } finally {
    await reader.cancel();
  }
}

it("resumes a truncated frame after applying the previous one once, with fresh headers", async () => {
  const room = "replay";
  const watches: Watch[] = [];
  const headers: string[] = [];
  const requests: string[] = [];
  const api = client(async (target, init) => {
    const path = new URL(target).pathname;
    requests.push(path);
    if (path === "/rspc/watch") {
      watches.push(watchInput(target));
      headers.push(init!.headers!.get("authorization")!);
      if (watches.length === 1) return interrupt(await fetch(target, init));
    }
    return fetch(target, init);
  });
  const feed = counterFeed(api, room, viewer());
  const key = feed.key;
  let firstCursor: string | undefined;
  const applied: number[] = [];
  const stop = new AbortController();
  const started = Promise.withResolvers<void>();
  const release = Promise.withResolvers<void>();
  const writer = { context: { auth: viewer() } };
  const run = feed.follow(stop.signal, async ({ value, cursor }) => {
    if (value === 0) {
      // Both writes land between snapshot and subscribe.
      await api.increment.mutate(room, writer);
      await api.increment.mutate(room, writer);
    }
    if (value === 1) {
      firstCursor = cursor;
      started.resolve();
      await release.promise;
    }
    applied.push(value);
  });
  try {
    await started.promise;
    expect(feed.current?.value).toBe(0);
    expect(watches).toEqual([{ room, after: feed.current?.cursor }]);
    release.resolve();
    await expect.poll(() => feed.current?.value).toBe(2);
    // Still live after replay.
    await api.increment.mutate(room, writer);
    await expect.poll(() => feed.current?.value).toBe(3);
    expect(applied).toEqual([0, 1, 2, 3]);
    expect(watches).toHaveLength(2);
    expect(watches[1]).toEqual({ room, after: firstCursor });
    expect(headers).toEqual(["Bearer ada:2", "Bearer ada:3"]);
    expect(feed.key).toBe(key);
    expect(key).toEqual(["watch", room, "ada"]);
    expect(requests).toEqual([
      "/rspc/snapshot",
      "/rspc/increment",
      "/rspc/increment",
      "/rspc/watch",
      "/rspc/watch",
      "/rspc/increment",
    ]);
  } finally {
    release.resolve();
    stop.abort();
    await run;
  }
});

it("resnapshots after the retained window expires and tails from the replacement", async () => {
  const room = "expiry";
  const watches: Watch[] = [];
  const api = client(async (target, init) => {
    if (target.startsWith(`${server.url}/watch?`)) {
      watches.push(watchInput(target));
      if (watches.length === 1) return sse(""); // EOF before the first frame
    }
    return fetch(target, init);
  });
  const feed = counterFeed(api, room, viewer());
  const writer = { context: { auth: viewer() } };
  const stop = new AbortController();
  const snapshots: string[] = [];
  const applied: number[] = [];
  const run = feed.follow(stop.signal, async ({ value, cursor }) => {
    applied.push(value);
    if (value === 0 || value === 3) snapshots.push(cursor);
    if (value === 0) {
      for (let i = 0; i < 3; i++) await api.increment.mutate(room, writer);
    }
    if (value === 3) await api.increment.mutate(room, writer);
  });
  try {
    await expect.poll(() => feed.current?.value).toBe(4);
    expect(applied).toEqual([0, 3, 4]);
    expect(watches.map(({ after }) => after)).toEqual([snapshots[0], snapshots[0], snapshots[1]]);
  } finally {
    stop.abort();
    await run;
  }
});

it("leaves a failed event unapplied and retries it only on explicit restart", async () => {
  const room = "failure";
  const api = client();
  const auth = viewer();
  const feed = counterFeed(api, room, auth);
  const stop = new AbortController();
  const failure = new RspcTransportError("application failed", {
    reconnectable: true,
  });
  const seen: number[] = [];
  await expect(
    feed.follow(stop.signal, async ({ value }) => {
      seen.push(value);
      if (value === 0) {
        await api.increment.mutate(room, { context: { auth } });
        await api.increment.mutate(room, { context: { auth } });
      } else throw failure;
    }),
  ).rejects.toBe(failure);
  expect(seen).toEqual([0, 1]);
  expect(feed.current?.value).toBe(0);
  const run = feed.follow(stop.signal, async ({ value }) => {
    seen.push(value);
  });
  try {
    await expect.poll(() => feed.current?.value).toBe(2);
    expect(seen).toEqual([0, 1, 1, 2]);
  } finally {
    stop.abort();
    await run;
  }
});

it("cancels backoff and discards the old checkpoint when switching viewer or room", async () => {
  const watches: Watch[] = [];
  const api = client(async (target, init) => {
    if (!target.startsWith(`${server.url}/watch?`)) return fetch(target, init);
    watches.push(watchInput(target));
    return sse("");
  });
  for (const [room, id] of [
    ["one", "ada"],
    ["one", "bea"],
    ["two", "ada"],
  ] as const) {
    const feed = counterFeed(api, room, viewer(id));
    expect(feed.current).toBeUndefined();
    const stop = new AbortController();
    const backingOff = Promise.withResolvers<number>();
    const run = feed.follow(stop.signal, async () => {}, backingOff.resolve);
    await backingOff.promise;
    stop.abort();
    await run;
    expect(feed.key).toEqual(["watch", room, id]);
    expect(watches.at(-1)).toEqual({ room, after: feed.current?.cursor });
  }
  expect(watches).toHaveLength(3);
  expect(new Set(watches.map(({ after }) => after)).size).toBe(3);
});

it("rejects foreign cursors even if a caller bypasses the feed", async () => {
  const api = client();
  const { cursor } = await api.snapshot.query("private", {
    context: { auth: viewer() },
  });
  for (const [room, id] of [
    ["private", "bea"],
    ["different", "ada"],
  ] as const) {
    const error = await new Promise((resolve, reject) => {
      api.watch.subscribe(
        { room, after: cursor },
        {
          context: { auth: viewer(id) },
          onData: reject,
          onError: resolve,
          onComplete: reject,
        },
      );
    });
    expect(error).toMatchObject({ kind: "domain", error: "Expired" });
  }
});

it("drains bounded work on overflow and reopens from the last accepted event", async () => {
  const watches: Watch[] = [];
  const api = client(async (target, init) => {
    if (!target.startsWith(`${server.url}/watch?`)) return fetch(target, init);
    watches.push(watchInput(target));
    const frame = (value: number) => {
      const data = { value, cursor: `event-${value}` };
      return `data: ${JSON.stringify({ type: "ok", data })}\n\n`;
    };
    // A single chunk outruns the consumer. Replay the ninth item on reconnect.
    if (watches.length > 1) return sse(frame(9) + 'data: {"type":"done"}\n\n');
    return sse(Array.from({ length: 9 }, (_, i) => frame(i + 1)).join(""));
  });
  const feed = counterFeed(api, "burst", viewer());
  const applied: number[] = [];
  await feed.follow(new AbortController().signal, async ({ value }) => {
    applied.push(value);
  });
  expect(applied).toEqual([0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
  expect(watches).toHaveLength(2);
  expect(watches[1]?.after).toBe("event-8");
});

it("stops on malformed frames without retrying", async () => {
  let attempts = 0;
  const api = client(async (target, init) => {
    if (!target.startsWith(`${server.url}/watch?`)) return fetch(target, init);
    attempts++;
    return sse("data: invalid\n\n");
  });
  const feed = counterFeed(api, "malformed", viewer());
  await expect(feed.follow(new AbortController().signal, async () => {})).rejects.toMatchObject({
    kind: "transport",
    reconnectable: false,
  });
  expect(attempts).toBe(1);
});
