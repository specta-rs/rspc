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

function assert(condition: unknown, message: string): asserts condition {
  if (!condition) throw new Error(message);
}

export async function test(baseUrl: string) {
  const client = createClient<paths>({ baseUrl });
  const post = (tenant: string, request: string, etag?: string) =>
    client.POST("/api/rpc/users.get", {
      params: { header: { "x-tenant-id": tenant, "x-rspc-etag": etag } },
      body: { input: { request, children: [{ request: "child" }] } },
    });

  // This generator exposes JSON query content as a string.
  const { data: read } = await client.GET("/api/rpc/users.get", {
    params: {
      header: { "x-tenant-id": "ok" },
      query: { input: JSON.stringify({ request: "a+b c" }) },
    },
  });
  assert(read && "data" in read && read.data.result === "a+b c", "invalid GET decoding");

  const { data: ok } = await post("ok", "root");
  assert(ok?.type === "ok" && "data" in ok && ok.fresh, "missing query result or freshness");
  assert(ok.data.children[0].result === "child", "recursive response did not match");
  const { data: cached } = await post("ok", "root", ok.fresh.etag);
  assert(cached && "unchanged" in cached && cached.unchanged === true, "expected unchanged");
  assert(cached.fresh.etag === ok.fresh.etag && !("data" in cached), "invalid cached result");

  const domain = await post("ok", "missing");
  assert(domain.response.status === 422 && domain.error?.type === "error", "expected domain error");
  assert(domain.error.error.code === "Missing", "unexpected domain error");
  const denied = await post("suspended", "root");
  assert(
    denied.response.status === 422 && denied.error?.type === "middleware_error",
    "expected middleware error",
  );
  assert(denied.error.error.code === "Suspended", "unexpected middleware error");

  const events = await client.POST("/api/rpc/users.events", {
    params: { header: { "x-tenant-id": "ok" } },
    body: { input: { request: "first" } },
    parseAs: "stream",
  });
  assert(
    events.data && events.response.headers.get("content-type") === "text/event-stream",
    "expected an event stream",
  );
  const wire = await new Response(events.data).text();
  assert(wire.includes('"result":"first"'), "missing subscription item");
  assert(wire.endsWith('data: {"type":"done"}\n\n'), "missing terminal frame");
}
