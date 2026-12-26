import { expect, expectTypeOf, it } from "vitest";

import { files } from "../test/download";
import { setupRustServer } from "../test/rust-server";
import {
  createClient,
  createDownload,
  httpTransport,
  type Procedures,
  RspcTransportError,
  withContext,
} from "./index";

type Photo = NonNullable<typeof files.photo.$types>;
type FileClientProcedures = {
  ping: { kind: "query"; input: null; output: null; error: never; context: { session: "secret" } };
};

const sessionContext = {
  keys: { session: { secret: true, http: "authorization", bearer: true } },
  procedures: [[["ping"], { session: true }]] as const,
};

const viewFor = (baseUrl: string, token: string) =>
  withContext(
    createClient<FileClientProcedures>({
      transport: httpTransport({ url: `${baseUrl}/rspc` }),
      context: sessionContext,
    }),
    { session: { id: token, value: () => token } },
  );

const fromRoute = (baseUrl: string, token = "test") =>
  createDownload(viewFor(baseUrl, token), files.photo, { baseUrl });
let download: ReturnType<typeof fromRoute>;
let url: string;
setupRustServer({
  packageName: "rspc-axum",
  target: "--example",
  binary: "download_server",
  features: "download",
  timeoutMs: 10000,
  onReady(line) {
    url = line;
    download = fromRoute(url);
  },
});

it("streams a typed, non-UTF-8 attachment outside the JSON procedure graph", async () => {
  expectTypeOf<{ photo: Photo }>().not.toExtend<Procedures>();
  expect(files.photo.maxBytes).toBe(1024);
  expectTypeOf(download).parameter(0).toEqualTypeOf<string>();
  const result = await download("photo");
  expect(result).toMatchObject({
    ok: true,
    filename: "photo.png",
    contentType: "image/png",
    contentLength: 7,
  });
  if (!result.ok) throw result.error;
  expect(new Uint8Array(await new Response(result.stream).arrayBuffer())).toEqual(
    new Uint8Array([0, 255, 254, 137, 80, 78, 71]),
  );
});

it("decodes typed pre-header errors and rejects missing context", async () => {
  const denied = fromRoute(url, "wrong");
  expect(await denied("photo")).toMatchObject({
    ok: false,
    error: { kind: "middleware", status: 403, error: "Denied" },
  });

  // Unauthenticated raw route fails with BadContext 401 on the server.
  const rawDownload = createDownload<Photo>(`${url}${files.photo.path}`, files.photo.maxBytes);
  expect(await rawDownload("photo")).toMatchObject({
    ok: false,
    error: {
      kind: "framework",
      code: "BadContext",
      status: 401,
      reason: "missing",
      key: "session",
    },
  });

  const result = await download("missing");
  if (result.ok || result.error.kind !== "domain") throw new Error("expected domain error");
  expectTypeOf(result.error.error).toEqualTypeOf<"NotFound">();
  expect(result.error.error).toBe("NotFound");
});

it("rejects known and streamed sizes beyond the consumer limit", async () => {
  const limited = createDownload(viewFor(url, "test"), files.photo, { baseUrl: url, maxBytes: 4 });
  expect(await limited("photo")).toMatchObject({
    ok: false,
    error: { kind: "transport" },
  });
  const result = await limited("unknown");
  if (!result.ok) throw result.error;
  await expect(new Response(result.stream).arrayBuffer()).rejects.toBeInstanceOf(
    RspcTransportError,
  );
});

it("fails reading after the first bytes on producer failure", async () => {
  const result = await download("error");
  if (!result.ok) throw result.error;
  const reader = result.stream.getReader();
  expect((await reader.read()).value).toEqual(new Uint8Array([0, 255, 254]));
  await expect(reader.read()).rejects.toBeInstanceOf(RspcTransportError);
});

it.each(["abort", "cancel"])("%s releases the only permit during an idle read", async (action) => {
  const controller = new AbortController();
  const result = await download("idle", {
    signal: controller.signal,
  });
  if (!result.ok) throw result.error;
  const reader = result.stream.getReader();
  expect((await reader.read()).done).toBe(false);
  expect(await download("missing")).toMatchObject({
    ok: false,
    error: { code: "Unavailable" },
  });
  const next = reader.read();
  if (action === "abort") {
    controller.abort();
    await expect(next).rejects.toBeInstanceOf(RspcTransportError);
  } else {
    await reader.cancel();
    expect((await next).done).toBe(true);
  }
  await expect
    .poll(() => download("missing"))
    .toMatchObject({ ok: false, error: { kind: "domain" } });
});
