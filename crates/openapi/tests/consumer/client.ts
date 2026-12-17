import createClient from "openapi-fetch";

import type { paths } from "./schema.js";

type Post = paths["/api/rpc/users.get"]["post"];
// @ts-expect-error The tenant header is required.
const missingHeader: Post["parameters"] = {};
// @ts-expect-error Request nodes use the deserialize name at every depth.
const wrongInput: Post["requestBody"]["content"]["application/json"] = {
  input: { request: "root", children: [{ result: "child" }] },
};
export const typeChecks = [missingHeader, wrongInput];

export async function test(baseUrl: string) {
  const client = createClient<paths>({ baseUrl });
  const post = (tenant: string, request: string) =>
    client.POST("/api/rpc/users.get", {
      params: { header: { "x-tenant-id": tenant } },
      body: { input: { request, children: [{ request: "child" }] } },
    });

  // This generator exposes JSON query content as a string.
  const read = await client.GET("/api/rpc/users.get", {
    params: {
      header: { "x-tenant-id": "ok" },
      query: { input: JSON.stringify({ request: "a+b c" }) },
    },
  });
  if (read.data?.data.result !== "a+b c") throw new Error("invalid GET decoding");

  const ok = await post("ok", "root");
  if (ok.data?.type !== "ok" || ok.data.data.children[0].result !== "child") {
    throw new Error("recursive response did not match");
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
}
