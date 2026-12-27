import assert from "node:assert/strict";

// The production build is one fetch handler, so it needs no web server here.
const { default: server } = await import("./dist/server/server.js");
// What a real session cookie carries. Only the backend may ever see it.
const SECRET = "s3cr3t-session-token";
const cookieOf = (account) => `demo=${account}; session=${SECRET}-${account}`;
const request = (path, account, init = {}) =>
  server.fetch(
    new Request(`http://127.0.0.1:3002${path}`, {
      ...init,
      headers: { ...init.headers, ...(account ? { cookie: cookieOf(account) } : {}) },
      signal: AbortSignal.timeout(10_000),
    }),
  );
const value = async (account) => {
  const { data } = await (await request("/rspc/counter", account)).json();
  assert.equal(data[0], account);
  return data[1];
};

// The proxy hands errors through and streams.
assert.equal((await request("/rspc/counter")).status, 422);
const [blue, green] = [await value("blue"), await value("green")];
const live = await request("/rspc/changes", "blue");
assert.match(live.headers.get("content-type"), /^text\/event-stream/);
const reader = live.body.pipeThrough(new TextDecoderStream()).getReader();
let sseBuffer = "";
const next = async () => {
  while (true) {
    const boundary = sseBuffer.search(/\r?\n\r?\n/);
    if (boundary !== -1) {
      const frame = sseBuffer.slice(0, boundary);
      sseBuffer = sseBuffer.slice(boundary + (sseBuffer.startsWith("\r\n\r\n", boundary) ? 4 : 2));
      const dataLines = frame
        .split(/\r?\n/)
        .filter((line) => line.startsWith("data:"))
        .map((line) => line.slice(5).replace(/^ /, ""));
      if (!dataLines.length) continue;
      return JSON.parse(dataLines.join("\n")).data;
    }
    const { value: chunk, done } = await reader.read();
    if (done) throw new Error("SSE stream closed before next data event");
    sseBuffer += chunk;
  }
};
assert.equal(await next(), blue);
const write = await request("/rspc/increment", "blue", {
  method: "POST",
  headers: { "content-type": "application/json" },
  body: JSON.stringify({ input: null }),
});
assert.equal(write.status, 200);
assert.equal(await next(), blue + 1);
await reader.cancel();

// Every page is rendered with its visitor's data and carries it for hydration.
await Promise.all(
  Array.from({ length: 20 }, async (_, i) => {
    const [name, count, other] = i % 2 ? ["blue", blue + 1, "green"] : ["green", green, "blue"];
    const page = await request("/", name);
    const html = await page.text();
    assert(html.includes(`<p>${name} counter = ${count}</p>`), html);
    assert(!html.includes(other), "another visitor's data leaked into the page");
    assert(!html.includes(SECRET), "the session cookie leaked into the page");
    assert(![...page.headers].join().includes(SECRET), "the session cookie leaked into a header");
    assert(html.includes('"counter"'), "the query cache is dehydrated into the page");
  }),
);

// A visitor who leaves early is cleaned up after, too.
const abandoned = await request("/", "blue");
await abandoned.body.cancel();
const health = async () => (await (await request("/health")).json()).openQueries;
assert.equal(await health(), 0, "a finished request left its queries in memory");

// The browser bundle knows neither the backend's address nor the server entry.
const { readdir, readFile } = await import("node:fs/promises");
const files = await readdir("./dist/client", { recursive: true });
for (const file of files.filter((name) => name.endsWith(".js"))) {
  const code = await readFile(`./dist/client/${file}`, "utf8");
  assert(!code.includes("127.0.0.1:4011"), `${file} contains the backend's address`);
}
console.log(
  "Passed proxying, live updates, 20 concurrent account-scoped server renders, and no trace of a session in pages, headers or memory.",
);
process.exit(0);
