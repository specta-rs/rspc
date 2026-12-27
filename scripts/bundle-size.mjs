#!/usr/bin/env node
/** Verifies consumer bundle gzip budgets and tree-shaking exclusions via esbuild metafiles. */

import { readdirSync, readFileSync } from "node:fs";
import { resolve } from "node:path";
import { gzipSync } from "node:zlib";

import { build } from "esbuild";

const ROOT = resolve(import.meta.dirname, "..");
const EXTERNAL = [
  "@tanstack/query-core",
  "@tanstack/react-query",
  "@tanstack/solid-query",
  "@tauri-apps/api",
  "react",
  "solid-js",
];

// The workspace root does not depend on these packages. Resolve consumer imports through
// each package's own exports. Let esbuild resolve dependencies (and respect external peers).
const workspace = {
  name: "workspace-exports",
  setup(builder) {
    builder.onResolve({ filter: /^@rspc\// }, ({ path, importer, kind }) => {
      if (importer !== "<stdin>") return;
      const pkg = path.split("/")[1];
      return builder.resolve(path, { kind, resolveDir: resolve(ROOT, "packages", pkg) });
    });
  },
};

const HTTP = `
  import { createClient, httpTransport } from "@rspc/client";
  const transport = httpTransport({ url: "/rpc" });
`;
const SSE = `
  import { createClient, httpTransport } from "@rspc/client";
  import { subscriptions } from "@rspc/client/sse";
  const transport = httpTransport({ url: "/rpc", subscriptions: subscriptions() });
`;
const SCOPED = `
  import { withContext } from "@rspc/client";
  const context = {
    keys: { tenant: { secret: false, http: "x-tenant" } },
    procedures: [[["todos", "list"], { tenant: true }]],
  };
  export const client = withContext(createClient({ transport, context }), { tenant: "acme" });
  export const list = () => client.todos.list.query();
`;
const FILES = `
  import { createDownload, createUpload } from "@rspc/client";
  export const download = createDownload("/files/get", 1048576);
  export const upload = createUpload("/files/add");
`;
const PLAIN = `
  ${HTTP}
  import { createTanstackQueryUtils } from "@rspc/tanstack-query";
  export const api = createTanstackQueryUtils(createClient({ transport }));
  export const list = api.todos.list.queryOptions();
  export const add = api.todos.add.mutationOptions();
`;
const REACT = `
  import { createRspcContext } from "@rspc/tanstack-query/react";
  import { useQuery, useMutation } from "@tanstack/react-query";
  export const client = createClient({ transport });
  export const ctx = createRspcContext();
  export function useTodos() {
    const api = ctx.useRspc();
    return [useQuery(api.todos.list.queryOptions()), useMutation(api.todos.add.mutationOptions())];
  }
`;
const FRESHNESS = `
  ${SSE}
  import { freshness } from "@rspc/tanstack-query/freshness";
  export const engine = freshness({ singleFlight: true });
`;
const OPTIMISTIC = `
  import { optimistic } from "@rspc/tanstack-query/optimistic";
  export const writes = optimistic();
`;
const SOLID_VIEW = `
  import { optimisticReads } from "@rspc/tanstack-query/solid";
  import { useQuery } from "@tanstack/solid-query";
  export const read = optimisticReads(useQuery);
`;
function utils(options) {
  return `
    import { createTanstackQueryUtils } from "@rspc/tanstack-query";
    export const api = createTanstackQueryUtils(createClient({ transport }), { ${options} });
  `;
}
const WITH_WRITES = `${HTTP} ${OPTIMISTIC} ${utils("optimistic: writes")}`;
const FULL = `
  ${FRESHNESS} ${OPTIMISTIC} ${utils("freshness: engine, optimistic: writes")}
  export const add = api.todos.add.mutationOptions({
    optimistic: ({ input }, update) => update(api.todos.list, rows => [...rows, input]),
  });
`;
const SOLID_FEED = `
  import { createChangeFeed } from "@rspc/tanstack-query/solid";
  export const feed = queryClient => createChangeFeed(api.changes, () => ({ queryClient }));
`;

// The `-view` scenarios are plain consumers that show writes in progress: `pending()` in React and the
// `optimisticReads` wrapper in Solid. The optimistic engine itself has its own scenarios and budgets.
const SCENARIOS = [
  { name: "client/unary", code: HTTP + SCOPED },
  {
    name: "client/subscriptions",
    code:
      SSE + SCOPED + `export const watch = onData => client.events.subscribe(null, { onData });`,
    sse: true,
  },
  {
    name: "client/files",
    code: FILES,
    files: true,
  },
  {
    name: "client/full",
    code: `
      ${SSE} ${SCOPED} ${FILES}
      import { parseChangeFeedEvent } from "@rspc/client";
      export const connectChangeFeed = onEvent => client.changes.subscribe(null, {
        onData(raw) {
          const event = parseChangeFeedEvent(raw);
          if (event) onEvent(event);
        },
      });
    `,
    sse: true,
    files: true,
    feed: true,
  },
  {
    name: "tq/plain-only",
    code: `export { createTanstackQueryUtils } from "@rspc/tanstack-query";`,
    externalClient: true,
  },
  { name: "tq/plain", code: PLAIN },
  { name: "tq/plain+react", code: HTTP + REACT },
  {
    name: "tq/plain+solid",
    code: PLAIN + `export { createSubscription } from "@rspc/tanstack-query/solid";`,
  },
  {
    name: "tq/plain+react-view",
    code: PLAIN + `export { pending } from "@rspc/tanstack-query";`,
  },
  { name: "tq/plain+solid-view", code: PLAIN + SOLID_VIEW },
  { name: "tq/optimistic", code: WITH_WRITES, optimistic: true },
  { name: "tq/optimistic+solid", code: WITH_WRITES + SOLID_VIEW, optimistic: true },
  {
    name: "tq/freshness+react",
    code: FRESHNESS + REACT + `export { useChangeFeed } from "@rspc/tanstack-query/react";`,
    freshness: true,
  },
  {
    name: "tq/freshness+solid",
    code: FRESHNESS + utils("freshness: engine") + SOLID_FEED,
    freshness: true,
  },
  {
    name: "tq/full",
    code: `
      ${FULL}
      import { attachChangeFeed } from "@rspc/tanstack-query/freshness";
      export const feed = queryClient => attachChangeFeed(queryClient, api.changes);
    `,
    freshness: true,
    optimistic: true,
  },
  {
    name: "tq/full+solid",
    code: FULL + SOLID_FEED + SOLID_VIEW,
    freshness: true,
    optimistic: true,
  },
  {
    name: "tauri/client",
    code: `
      import { createClient } from "@rspc/client";
      import { tauriTransport } from "@rspc/tauri";
      export const client = createClient({ transport: tauriTransport() });
    `,
  },
];

const failures = [];
function checkDist(pkg, allowed, pattern, label) {
  const dir = resolve(ROOT, "packages", pkg, "dist");
  const hits = readdirSync(dir).filter(
    (file) => file.endsWith(".js") && pattern.test(readFileSync(resolve(dir, file), "utf8")),
  );
  if (hits.length !== 1 || hits[0] !== allowed) {
    failures.push(
      `Expected ${label} only in ${pkg}/dist/${allowed}, found in ${hits.join(", ") || "no chunks"}`,
    );
  }
}
checkDist("client", "sse.js", /createSseParser/, "SSE parser code");
checkDist(
  "tanstack-query",
  "freshness.js",
  /transitionScope|acquireSharedChangeFeed/,
  "freshness machine code",
);
checkDist("tanstack-query", "optimistic.js", /OptimisticState/, "optimistic engine code");

function bundleOptions(code, externalClient = false) {
  return {
    absWorkingDir: ROOT,
    // Ignore packages/tsconfig.json paths. They would bundle src alongside the published dist.
    tsconfigRaw: {},
    stdin: { contents: code, resolveDir: ROOT },
    bundle: true,
    write: false,
    treeShaking: true,
    format: "esm",
    target: "es2022",
    platform: "browser",
    define: { "process.env.NODE_ENV": '"production"' },
    external: externalClient ? [...EXTERNAL, "@rspc/client"] : EXTERNAL,
    plugins: [workspace],
  };
}

// An unused transport import must not retain its platform peer in a browser build.
const unused = await build(bundleOptions(`import { tauriTransport } from "@rspc/tauri";`));
if (unused.outputFiles[0].contents.byteLength) failures.push("Unused Tauri import emitted code");

async function measure(scenario) {
  const options = bundleOptions(scenario.code, scenario.externalClient);
  const [raw, min] = await Promise.all([
    build(options),
    build({ ...options, minify: true, metafile: true }),
  ]);
  const [output] = Object.values(min.metafile.outputs);
  const shipped = Object.keys(output.inputs).filter(
    (path) => output.inputs[path].bytesInOutput > 0,
  );
  const includes = (part) => shipped.some((path) => path.includes(part));
  const check = (label, present, expected) => {
    if (present !== Boolean(expected)) {
      failures.push(`${scenario.name}: ${label} ${present ? "leaked" : "missing"}`);
    }
  };
  check("client", includes("packages/client/dist/"), !scenario.externalClient);
  check(
    "workspace sources",
    shipped.some((path) => /^packages\/[^/]+\/src\//.test(path)),
    false,
  );
  check("Tauri IPC", includes("tauri/dist/"), scenario.name === "tauri/client");
  check(
    "SSE parser",
    includes("client/dist/sse.js") || includes("sse-parser"),
    scenario.sse || scenario.freshness,
  );
  check(
    "freshness engine",
    includes("tanstack-query/dist/freshness.js") ||
      includes("freshness-machine") ||
      includes("invalidation"),
    scenario.freshness,
  );
  // Only consumers that opt in to optimistic writes should ship the engine.
  check("optimistic engine", includes("tanstack-query/dist/optimistic"), scenario.optimistic);

  // Some helpers share a chunk with the core API. Check the surviving declarations
  // in the tree-shaken build before esbuild renames them.
  const js = raw.outputFiles[0].text;
  if (scenario.name === "tq/plain") {
    check(
      "subscription state",
      /\b(IDLE_STATE|CONNECTING_STATE|IDLE_CHANGE_FEED_SNAPSHOT)\b/.test(js),
      false,
    );
  }
  if (scenario.name === "client/files") check("unused context keys", js.includes("NO_KEYS"), false);
  if (scenario.name === "tauri/client") {
    check("HTTP transport", js.includes("function httpTransport("), false);
    check("single-flight encoder", js.includes("function prepareOffers("), false);
  }
  check("upload", js.includes("function createUpload("), scenario.files);
  check("download", js.includes("function createDownload("), scenario.files);
  check(
    "change feed parser",
    js.includes("function parseChangeFeedEvent("),
    scenario.feed || scenario.freshness,
  );
  const bytes = min.outputFiles[0].contents;
  return {
    raw: raw.outputFiles[0].contents.byteLength,
    minified: bytes.byteLength,
    gzip: gzipSync(bytes, { level: 9 }).byteLength,
  };
}

// Fixed gzip ceilings, initially 15% above the measured sizes rounded up to 100 bytes.
const budgets = JSON.parse(readFileSync(resolve(ROOT, "scripts/bundle-budgets.json"), "utf8"));
for (const name of Object.keys(budgets)) {
  if (!SCENARIOS.some((scenario) => scenario.name === name))
    failures.push(`Unused budget: ${name}`);
}
const heading =
  "Scenario                  Raw (B)  Minified (B)  Gzip (B)  Budget (B)  Headroom  Status";
console.log(`\n${heading}\n${"-".repeat(heading.length)}`);
for (const scenario of SCENARIOS) {
  const { name } = scenario;
  const before = failures.length;
  const { raw, minified, gzip } = await measure(scenario);
  const max = budgets[name]?.maxGzipBytes ?? 0;
  if (!Number.isSafeInteger(max) || max <= 0)
    failures.push(`${name}: missing or invalid gzip budget`);
  else if (gzip > max) failures.push(`${name}: gzip ${gzip} B exceeds budget ${max} B`);
  const headroom = `${max >= gzip ? "+" : ""}${max - gzip} B`;
  const status = failures.length === before ? "OK" : "FAIL";
  console.log(
    `${name.padEnd(22)} ${String(raw).padStart(10)} ${String(minified).padStart(13)} ${String(gzip).padStart(9)} ${String(max).padStart(11)} ${headroom.padStart(9)}  ${status}`,
  );
}

if (failures.length) {
  console.error("\nBundle check FAILED:\n" + failures.map((f) => `  - ${f}`).join("\n"));
  process.exit(1);
}
console.log("\nAll bundle budgets and module-exclusion invariants passed.");
