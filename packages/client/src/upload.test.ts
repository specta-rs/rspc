import { expect, expectTypeOf, it, vi } from "vitest";

import { setupRustServer } from "../test/rust-server";
import { files } from "../test/upload";
import {
  type Client,
  createClient,
  createUpload,
  httpTransport,
  isRspcError,
  RspcTransportError,
  withContext,
} from "./index";

type Photo = NonNullable<typeof files.photos.$types>;
// @ts-expect-error Uploads cannot be bound to the JSON/IPC client.
type _InvalidClient = Client<{ photos: Photo }>;

type FileClientProcedures = {
  ping: { kind: "query"; input: null; output: null; error: never; context: { session: "secret" } };
};
const sessionContext = {
  keys: { session: { secret: true, http: "authorization", bearer: true } },
  procedures: [[["ping"], { session: true }]] as const,
};

let url: string;
setupRustServer({
  packageName: "rspc-axum",
  target: "--example",
  binary: "upload_server",
  features: "upload",
  timeoutMs: 10_000,
  onReady(line) {
    url = line;
  },
});

const uploadFor = (token = "test") =>
  createUpload(
    withContext(
      createClient<FileClientProcedures>({
        transport: httpTransport({ url: `${url}/rspc` }),
        context: sessionContext,
      }),
      { session: { id: token, value: () => token } },
    ),
    files.photos,
    { baseUrl: url },
  );

const extraHeaders = { "Content-Type": "application/json" };

it("posts real multipart binary and typed metadata to Axum", async () => {
  const upload = uploadFor();
  expectTypeOf(upload).parameter(0).toEqualTypeOf<{ album: number }>();
  expectTypeOf(upload).returns.toEqualTypeOf<Promise<number[]>>();
  expect(files.photos.maxBytes).toBe(131072);
  const bytes = Uint8Array.from({ length: 65537 }, (_, i) => i % 256);
  const result = await upload({ album: 1 }, new File([bytes], "x"), { headers: extraHeaders });
  expect(new Uint8Array(result)).toEqual(bytes);
  await expect(
    upload({ album: 1 }, new Blob([new Uint8Array(131073)]), { headers: extraHeaders }),
  ).rejects.toMatchObject({ code: "PayloadTooLarge" });
});

it("decodes rejected authentication and domain errors", async () => {
  const upload = uploadFor();
  const rawUpload = createUpload<Photo>(`${url}${files.photos.path}`);
  // Node can get EPIPE while streaming multipart into a server that has
  // already rejected the headers. Send this tiny fixture in one write.
  const realFetch = globalThis.fetch;
  const fetch = vi.spyOn(globalThis, "fetch").mockImplementationOnce(async (input, init) => {
    const request = new Request(input, init);
    return realFetch(request.url, {
      ...init,
      headers: request.headers,
      body: await request.arrayBuffer(),
    });
  });
  try {
    await expect(rawUpload({ album: 1 }, new Blob())).rejects.toMatchObject({
      code: "BadContext",
      status: 401,
      reason: "missing",
      key: "session",
    });
  } finally {
    fetch.mockRestore();
  }
  try {
    await upload({ album: 0 }, new Blob(), { headers: extraHeaders });
    expect.unreachable("expected domain error");
  } catch (error) {
    if (!isRspcError<Photo["error"]>(error) || error.kind !== "domain") throw error;
    expectTypeOf(error.error).toEqualTypeOf<"UnknownAlbum">();
    expect(error.error).toBe("UnknownAlbum");
  }
});

it("never retries or follows redirects and rejects binary disguised as JSON", async () => {
  const upload = uploadFor();
  const fetch = vi.spyOn(globalThis, "fetch").mockResolvedValue(
    new Response('{"type":"ok","data":[]}', {
      headers: { "content-type": "application/octet-stream" },
    }),
  );
  try {
    const signal = AbortSignal.abort(new Error("cancelled"));
    await expect(upload({ album: 1 }, new Blob(), { signal })).rejects.toBe(signal.reason);
    await expect(upload({ album: 1 }, new Blob())).rejects.toBeInstanceOf(RspcTransportError);
    expect(fetch).toHaveBeenCalledTimes(1);
    expect(fetch.mock.calls[0]?.[1]?.redirect).toBe("error");
  } finally {
    fetch.mockRestore();
  }
});
