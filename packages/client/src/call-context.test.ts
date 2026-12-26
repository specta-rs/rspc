// Regression tests for call context semantics agreed in the CallContext design review.
import { describe, expect, it, vi } from "vitest";

import {
  type ContextProvider,
  createClient,
  createDownload,
  createUpload,
  type FetchLike,
  type FileRoute,
  type HttpTransportOptions,
  httpTransport,
  type RouterContext,
  type Transport,
  withContext,
} from "./index";
import { subscriptions } from "./sse";

type Procedures = {
  ping: { kind: "query"; input: null; output: string; error: never };
  profile: {
    kind: "query";
    input: null;
    output: string;
    error: never;
    context: { session: "secret"; org?: "public" };
  };
  feed: {
    kind: "subscription";
    input: null;
    output: string;
    error: never;
    context: { session: "secret" };
  };
  save: {
    kind: "mutation";
    input: string;
    output: string;
    error: never;
    context: { session: "secret" };
  };
  visit: {
    kind: "mutation";
    input: string;
    output: string;
    error: never;
    context: { session?: "secret" };
  };
  reset: { kind: "mutation"; input: null; output: string; error: never };
  rename: { kind: "mutation"; input: string | null; output: string; error: never };
};

const context: RouterContext = {
  keys: {
    session: { secret: true, http: "authorization", bearer: true },
    org: { secret: false, http: "x-org" },
  },
  procedures: [
    [["profile"], { session: true, org: false }],
    [["feed"], { session: true }],
    [["save"], { session: true }],
    [["visit"], { session: false }],
  ],
};

const reply = (data: unknown) =>
  new Response(JSON.stringify({ type: "ok", data }), {
    headers: { "Content-Type": "application/json" },
  });
const provider = (value: ContextProvider["value"], id = "alice"): ContextProvider => ({
  id,
  value,
});
const badContext = (reason: string, key = "session") => ({
  kind: "framework",
  code: "BadContext",
  reason,
  key,
  status: undefined,
});

function setup(options: Partial<HttpTransportOptions> = {}) {
  const fetch = vi.fn<FetchLike>(async () => reply("ok"));
  const client = createClient<Procedures>({
    context,
    transport: httpTransport({
      url: "/rspc",
      fetch,
      headers: options.headers,
      subscriptions: subscriptions(),
    }),
  });
  return { client, fetch };
}

/** A transport wrapper that calls `inner` up to twice, as an application's retry layer would. */
function retrying(inner: Transport): Transport {
  return {
    ...inner,
    mutation: (path, input, opts) =>
      inner.mutation(path, input, opts).catch(() => inner.mutation(path, input, opts)),
  };
}

describe("write certainty across a retrying transport", () => {
  const run = async (value: ContextProvider["value"], fetch: FetchLike) => {
    const client = createClient<Procedures>({
      context,
      transport: retrying(httpTransport({ url: "/rspc", fetch })),
    });
    return withContext(client, { session: provider(value) }).save.outcome("draft");
  };

  it("stays unknown when an unanswered attempt is followed by a local failure", async () => {
    const value = vi.fn().mockResolvedValueOnce("token").mockResolvedValue(null);
    const fetch = vi.fn<FetchLike>().mockRejectedValue(new TypeError("connection reset"));
    await expect(run(value, fetch)).resolves.toMatchObject({ write: "unknown" });
    expect(value).toHaveBeenCalledTimes(2);
    expect(fetch).toHaveBeenCalledOnce();
  });

  it("becomes unknown when a local failure is followed by an unanswered attempt", async () => {
    const value = vi.fn().mockResolvedValueOnce(null).mockResolvedValue("token");
    const fetch = vi.fn<FetchLike>().mockRejectedValue(new TypeError("connection reset"));
    await expect(run(value, fetch)).resolves.toMatchObject({ write: "unknown" });
    expect(fetch).toHaveBeenCalledOnce();
  });

  it("is rejected when no attempt got past the provider", async () => {
    const fetch = vi.fn<FetchLike>();
    await expect(run(() => null, fetch)).resolves.toMatchObject({
      write: "rejected",
      failure: { kind: "provider", cause: badContext("missing") },
    });
    expect(fetch).not.toHaveBeenCalled();
  });
});

describe("bound values", () => {
  it.each([null, undefined, ""])(
    "never turns a provider that returns %j into an anonymous call",
    async (missing) => {
      const { client, fetch } = setup();
      const view = withContext(client, { session: provider(async () => missing), org: null });
      await expect(view.profile.query()).rejects.toMatchObject(badContext("missing"));
      // `visit` accepts anonymous calls, which makes the downgrade tempting and still wrong.
      await expect(view.visit.outcome("home")).resolves.toMatchObject({
        write: "rejected",
        failure: { kind: "provider", cause: badContext("missing") },
      });
      expect(fetch).not.toHaveBeenCalled();

      await withContext(client, { session: null }).visit.mutate("home");
      expect(fetch.mock.calls[0]?.[1]?.headers?.has("authorization")).toBe(false);
    },
  );

  it("frames a bearer token once and rejects one that is already framed", async () => {
    const { client, fetch } = setup();
    const query = (token: string) =>
      withContext(client, { session: provider(() => token), org: null }).profile.query();
    await query("raw");
    expect(fetch.mock.calls[0]?.[1]?.headers?.get("authorization")).toBe("Bearer raw");
    for (const framed of ["Bearer raw", "bearer raw"]) {
      await expect(query(framed)).rejects.toMatchObject(badContext("invalid"));
    }
    expect(fetch).toHaveBeenCalledOnce();
  });

  it("resolves transport headers and every provider concurrently", async () => {
    const started: string[] = [];
    const all = Promise.withResolvers<void>();
    // Each callback waits for the other two, so any sequential order would never settle.
    const join = async (name: string) => {
      if (started.push(name) === 3) all.resolve();
      await all.promise;
      return name;
    };
    const { client, fetch } = setup({ headers: async () => ({ "x-trace": await join("trace") }) });
    await withContext(client, {
      session: provider(() => join("session")),
      org: provider(() => join("org"), "acme"),
    }).profile.query();
    const headers = fetch.mock.calls[0]?.[1]?.headers;
    expect(["x-trace", "authorization", "x-org"].map((h) => headers?.get(h))).toEqual([
      "trace",
      "Bearer session",
      "org",
    ]);
  });
});

describe("calls that cannot be sent", () => {
  it("reject asynchronously, whether unbound, waiting or absent", async () => {
    const { client, fetch } = setup();
    const views = [
      client,
      withContext(client, { session: undefined, org: undefined }),
      withContext(client, { session: null, org: null }),
      // Mentioning a bound key again replaces it, also with "not known yet".
      withContext(withContext(client, { session: provider(() => "t"), org: "acme" }), {
        session: undefined,
      }),
    ] as any[];
    for (const view of views) {
      const onError = vi.fn();
      const calls: Promise<unknown>[] = [
        view.profile.query(),
        view.save.mutate("x"),
        view.save.execute("x", {}),
      ];
      view.feed.subscribe(null, { onError });
      expect(onError).not.toHaveBeenCalled();
      for (const call of calls) await expect(call).rejects.toMatchObject({ code: "BadContext" });
      await expect(view.save.outcome("x")).resolves.toMatchObject({ write: "rejected" });
      await vi.waitFor(() =>
        expect(onError).toHaveBeenCalledExactlyOnceWith(
          expect.objectContaining(badContext("missing")),
        ),
      );
    }
    expect(fetch).not.toHaveBeenCalled();
  });

  it("reject ambient headers that collide with any registered key, even on public calls", async () => {
    for (const [name, key] of [
      ["Authorization", "session"],
      ["X-Org", "org"],
    ]) {
      const ambient = setup({ headers: { [name]: "smuggled" } });
      await expect(ambient.client.ping.query()).rejects.toMatchObject(badContext("invalid", key));
      const perCall = setup();
      await expect(
        perCall.client.ping.query(null, { headers: { [name]: "smuggled" } }),
      ).rejects.toMatchObject(badContext("invalid", key));
      expect(ambient.fetch).not.toHaveBeenCalled();
      expect(perCall.fetch).not.toHaveBeenCalled();
    }
  });
});

describe("file routes", () => {
  type Upload = {
    kind: "upload";
    input: null;
    output: string;
    error: never;
    context: { session: "secret" };
  };
  type Download = {
    kind: "download";
    input: null;
    error: never;
    middlewareError: never;
    context: { session: "secret" };
  };
  const descriptor = {
    path: "/file",
    maxBytes: 8,
    context: { session: { header: "authorization", bearer: true, required: true, secret: true } },
  };
  const upload: FileRoute<Upload> = { kind: "upload", ...descriptor };
  const download: FileRoute<Download> = { kind: "download", ...descriptor };
  const file = new Blob(["x"]);

  it("reject colliding headers of keys the route itself does not declare", async () => {
    const view = withContext(setup().client, { session: provider(() => "t") });
    const headers = { "x-org": "smuggled" };
    await expect(createUpload(view, upload)(null, file, { headers })).rejects.toMatchObject(
      badContext("invalid", "org"),
    );
    await expect(createDownload(view, download)(null, { headers })).resolves.toMatchObject({
      ok: false,
      error: badContext("invalid", "org"),
    });
  });

  it("stop waiting for a provider as soon as the call is aborted", async () => {
    const never = new Promise<string>(() => {});
    const view = withContext(setup().client, { session: provider(() => never) });
    const abort = new AbortController();
    const reason = new Error("navigated away");
    const uploading = createUpload(view, upload)(null, file, { signal: abort.signal });
    const downloading = createDownload(view, download)(null, { signal: abort.signal });
    abort.abort(reason);
    await expect(uploading).rejects.toBe(reason);
    await expect(downloading).resolves.toMatchObject({ ok: false, error: { cause: reason } });
  });
});

it("types mutation inputs strictly and accepts any identity where one view was named", () => {
  const { client } = setup();
  // Never called. Type checks only.
  const check = (event: { type: "click" }) => {
    void client.reset.mutate();
    void client.reset.execute(undefined, {});
    void client.reset.outcome();
    // @ts-expect-error a unit input takes no argument, not even null
    void client.reset.mutate(null);
    // @ts-expect-error same for execute
    void client.reset.execute(null, {});
    // @ts-expect-error same for outcome
    void client.reset.outcome(null);
    // @ts-expect-error `onClick={client.reset.mutate}` does not compile
    const onClick: (e: typeof event) => void = client.reset.mutate;

    void client.rename.mutate(null);
    void client.rename.mutate("Ada");
    void client.rename.execute(null, {});
    void client.rename.outcome(null);
    // @ts-expect-error a nullable input needs an explicit null
    void client.rename.mutate();
    // @ts-expect-error same for outcome
    void client.rename.outcome();
    // Reads stay lenient.
    void client.ping.query();
    void client.ping.query(null);

    const org1 = withContext(client, {
      session: { id: "u", value: async ({ signal }) => (signal?.aborted ? null : "t") },
      org: "org_1",
    });
    const load = (view: typeof org1) => view.profile.query();
    void load(withContext(client, { session: provider(() => "t"), org: "org_2" }));
    return onClick;
  };
  expect(check).toBeTypeOf("function");
});
