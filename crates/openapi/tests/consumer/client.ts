import createClient from "openapi-fetch";

import type { paths } from "./schema.js";

type Post = paths["/api/rpc/users.get"]["post"];
// @ts-expect-error The tenant header is required.
const missingHeader: Post["parameters"] = {};
const wrongInput: Post["requestBody"]["content"]["application/json"] = {
  // @ts-expect-error Request nodes use the deserialize name at every depth.
  input: { request: "root", children: [{ result: "child" }] },
};
type Write = paths["/api/rpc/write%20%3F"]["post"];
type Change = NonNullable<Write["responses"][200]["content"]["application/json"]["change"]>;
const receipts: Change[] = [{ tags: ["users"] }, { evict: ["users"] }];
// @ts-expect-error A receipt always has at least one set of tags.
const emptyReceipt: Change = {};
export const typeChecks = [missingHeader, wrongInput, receipts, emptyReceipt];

export async function test(baseUrl: string) {
  const client = createClient<paths>({ baseUrl });
  const post = (tenant: string, request: string, etag?: string) =>
    client.POST("/api/rpc/users.get", {
      params: { header: { "x-tenant-id": tenant, "x-rspc-etag": etag } },
      body: { input: { request, children: [{ request: "child" }] } },
    });

  // This generator exposes JSON query content as a string.
  const read = await client.GET("/api/rpc/users.get", {
    params: {
      header: { "x-tenant-id": "ok" },
      query: { input: JSON.stringify({ request: "a+b c" }) },
    },
  });
  if (!read.data || !("data" in read.data) || read.data.data.result !== "a+b c") {
    throw new Error("invalid GET decoding");
  }

  const ok = await post("ok", "root");
  if (
    ok.data?.type !== "ok" ||
    !("data" in ok.data) ||
    ok.data.data.children[0].result !== "child" ||
    !ok.data.fresh
  ) {
    throw new Error("recursive response did not match");
  }
  const cached = await post("ok", "root", ok.data.fresh.etag);
  if (
    !cached.data ||
    !("unchanged" in cached.data) ||
    cached.data.unchanged !== true ||
    cached.data.fresh.etag !== ok.data.fresh.etag ||
    "data" in cached.data
  ) {
    throw new Error("expected an unchanged query response");
  }
  const domain = await post("ok", "missing");
  if (
    domain.response.status !== 422 ||
    domain.error?.type !== "error" ||
    domain.error.error.code !== "Missing"
  ) {
    throw new Error("unexpected domain response");
  }
  const denied = await post("suspended", "root");
  if (
    denied.response.status !== 422 ||
    denied.error?.type !== "middleware_error" ||
    denied.error.error.code !== "Suspended"
  ) {
    throw new Error("unexpected middleware response");
  }

  const events = await client.POST("/api/rpc/users.events", {
    params: { header: { "x-tenant-id": "ok" } },
    body: { input: { request: "first" } },
    parseAs: "stream",
  });
  if (!events.data || events.response.headers.get("content-type") !== "text/event-stream") {
    throw new Error("expected an event stream");
  }
  const wire = await new Response(events.data).text();
  if (!wire.includes('"result":"first"') || !wire.endsWith('data: {"type":"done"}\n\n')) {
    throw new Error("unexpected subscription frames");
  }
}
