import { expect, expectTypeOf, it } from "vitest";

import { files } from "../test/download";
import { setupRustServer } from "../test/rust-server";
import { createDownload, type Procedures, RspcTransportError } from "./index";

type Photo = NonNullable<typeof files.photo.$types>;
const fromRoute = (baseUrl: string) => createDownload(files.photo, { baseUrl });
let download: ReturnType<typeof fromRoute>;
let url: string;
const headers = { authorization: "test" };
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
  const result = await download("photo", { headers });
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

it("decodes typed pre-header errors", async () => {
  expect(await download("photo")).toMatchObject({
    ok: false,
    error: { kind: "middleware", status: 403, error: "Denied" },
  });
  const result = await download("missing", { headers });
  if (result.ok || result.error.kind !== "domain") throw new Error("expected domain error");
  expectTypeOf(result.error.error).toEqualTypeOf<"NotFound">();
  expect(result.error.error).toBe("NotFound");
});

it("rejects known and streamed sizes beyond the consumer limit", async () => {
  const limited = createDownload(files.photo, { baseUrl: url, maxBytes: 4 });
  expect(await limited("photo", { headers })).toMatchObject({
    ok: false,
    error: { kind: "transport" },
  });
  const result = await limited("unknown", { headers });
  if (!result.ok) throw result.error;
  await expect(new Response(result.stream).arrayBuffer()).rejects.toBeInstanceOf(
    RspcTransportError,
  );
});

it("fails reading after the first bytes on producer failure", async () => {
  const result = await download("error", { headers });
  if (!result.ok) throw result.error;
  const reader = result.stream.getReader();
  expect((await reader.read()).value).toEqual(new Uint8Array([0, 255, 254]));
  await expect(reader.read()).rejects.toBeInstanceOf(RspcTransportError);
});

it.each(["abort", "cancel"])("%s releases the only permit during an idle read", async (action) => {
  const controller = new AbortController();
  const result = await download("idle", {
    headers,
    signal: controller.signal,
  });
  if (!result.ok) throw result.error;
  const reader = result.stream.getReader();
  expect((await reader.read()).done).toBe(false);
  expect(await download("missing", { headers })).toMatchObject({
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
    .poll(() => download("missing", { headers }))
    .toMatchObject({ ok: false, error: { kind: "domain" } });
});
