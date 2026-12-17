import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";

const manifest = JSON.parse(
  await readFile(new URL(".next/prerender-manifest.json", import.meta.url), "utf8"),
);
assert(!Object.hasOwn(manifest.routes, "/rsc-prefetch"));

const request = (path, account, init = {}) =>
  fetch(`http://127.0.0.1:3001${path}`, {
    ...init,
    headers: {
      ...init.headers,
      ...(account ? { cookie: `demo=${account}` } : {}),
    },
    signal: AbortSignal.timeout(10000),
  });
assert.equal((await request("/rspc/counter")).status, 422);
const snapshot = async (account) => {
  const result = await (await request("/rspc/counter", account)).json();
  assert.equal(result.data[0], account);
  return result.data[1];
};
const green = await snapshot("green");
const blue = await snapshot("blue");
const live = await request("/rspc/changes", "blue");
assert.match(live.headers.get("content-type"), /^text\/event-stream/);
const reader = live.body.pipeThrough(new TextDecoderStream()).getReader();
let pending = "";
async function nextValue() {
  for (;;) {
    const pos = pending.indexOf("\n");
    if (pos === -1) {
      const { done, value } = await reader.read();
      assert(!done);
      pending += value;
      continue;
    }
    const line = pending.slice(0, pos);
    pending = pending.slice(pos + 1);
    if (line.startsWith("data:")) return JSON.parse(line.slice(5)).data;
  }
}
try {
  assert.equal(await nextValue(), blue);
  const write = await request("/rspc/increment", "blue", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ input: null }),
  });
  assert.equal(write.status, 200);
  assert.equal(await nextValue(), blue + 1);
} finally {
  await reader.cancel();
}
assert.equal(await snapshot("green"), green);
await Promise.all(
  Array.from({ length: 20 }, async (_, i) => {
    const [name, value, other] = i % 2 ? ["blue", blue + 1, "green"] : ["green", green, "blue"];
    const html = await (await request("/rsc-prefetch", name)).text();
    assert(html.includes(`<p>${name} counter = ${value}</p>`));
    assert(!html.includes(`${other} counter =`));
  }),
);
console.log(
  "Passed dynamic rendering, anonymous rejection, live update and 20 concurrent account-scoped renders.",
);
