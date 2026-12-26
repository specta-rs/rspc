#!/usr/bin/env node
/** Verifies consumer bundle gzip budgets and tree-shaking exclusions via esbuild metafiles. */

import { readdirSync, readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { gzipSync } from "node:zlib";

import { build } from "esbuild";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const EXTERNAL = [
  "@tanstack/query-core",
  "@tanstack/react-query",
  "@tauri-apps/api",
  "@tauri-apps/api/*",
  "react",
  "react/jsx-runtime",
  "solid-js",
];
const NO_SSE = ["packages/client/dist/sse.js", "sse-parser"];
const NO_FRESHNESS = [
  ...NO_SSE,
  "packages/tanstack-query/dist/freshness.js",
  "freshness-machine",
  "invalidation",
];

const ALIAS = {
  "@rspc/client/sse": resolve(ROOT, "packages/client/dist/sse.js"),
  "@rspc/client": resolve(ROOT, "packages/client/dist/index.js"),
  "@rspc/tanstack-query/freshness": resolve(ROOT, "packages/tanstack-query/dist/freshness.js"),
  "@rspc/tanstack-query/optimistic": resolve(ROOT, "packages/tanstack-query/dist/optimistic.js"),
  "@rspc/tanstack-query/react": resolve(ROOT, "packages/tanstack-query/dist/react.js"),
  "@rspc/tanstack-query/solid": resolve(ROOT, "packages/tanstack-query/dist/solid.js"),
  "@rspc/tanstack-query": resolve(ROOT, "packages/tanstack-query/dist/index.js"),
  "@rspc/tauri": resolve(ROOT, "packages/tauri/dist/index.js"),
};

const C = `import { createClient, httpTransport } from "@rspc/client";`;
const U = `export const c = createClient({ transport: httpTransport({ url: "/rpc" }) });`;
// The `-view` scenarios are plain consumers that show writes in progress: `pending()` in React and the
// `optimisticReads` wrapper in Solid. The optimistic engine itself has its own scenarios and budgets.
const SCENARIOS = [
  { name: "client/unary", code: `${C} ${U}`, forbid: NO_SSE },
  {
    name: "client/subscriptions",
    code: `${C} import { subscriptions } from "@rspc/client/sse"; export const c = createClient({ transport: httpTransport({ url: "/rpc", subscriptions: subscriptions() }) });`,
    forbid: [],
  },
  {
    name: "tq/plain-only",
    code: `export { createTanstackQueryUtils } from "@rspc/tanstack-query";`,
    forbid: NO_FRESHNESS,
    ext: ["@rspc/client"],
  },
  {
    name: "tq/plain",
    code: `${C} import { createTanstackQueryUtils } from "@rspc/tanstack-query"; export const api = createTanstackQueryUtils(createClient({ transport: httpTransport({ url: "/rpc" }) }));`,
    forbid: NO_FRESHNESS,
  },
  {
    name: "tq/plain+react",
    code: `${C} import { createRspcContext } from "@rspc/tanstack-query/react"; export const ctx = createRspcContext(); ${U}`,
    forbid: NO_FRESHNESS,
  },
  {
    name: "tq/plain+solid",
    code: `${C} import { createTanstackQueryUtils } from "@rspc/tanstack-query"; import { createSubscription } from "@rspc/tanstack-query/solid"; export const api = createTanstackQueryUtils(createClient({ transport: httpTransport({ url: "/rpc" }) })); export { createSubscription };`,
    forbid: NO_FRESHNESS,
  },
  {
    name: "tq/plain+react-view",
    code: `${C} import { createTanstackQueryUtils } from "@rspc/tanstack-query"; export const api = createTanstackQueryUtils(createClient({ transport: httpTransport({ url: "/rpc" }) })); export { pending } from "@rspc/tanstack-query";`,
    forbid: NO_FRESHNESS,
  },
  {
    name: "tq/plain+solid-view",
    code: `${C} import { createTanstackQueryUtils } from "@rspc/tanstack-query"; import { optimisticReads } from "@rspc/tanstack-query/solid"; export const api = createTanstackQueryUtils(createClient({ transport: httpTransport({ url: "/rpc" }) })); export { optimisticReads };`,
    forbid: NO_FRESHNESS,
  },
  {
    name: "tq/optimistic+react",
    code: `${C} import { createTanstackQueryUtils } from "@rspc/tanstack-query"; import { optimistic } from "@rspc/tanstack-query/optimistic"; export const api = createTanstackQueryUtils(createClient({ transport: httpTransport({ url: "/rpc" }) }), { optimistic: optimistic() });`,
    forbid: NO_FRESHNESS,
  },
  {
    name: "tq/optimistic+solid",
    code: `${C} import { createTanstackQueryUtils } from "@rspc/tanstack-query"; import { optimistic } from "@rspc/tanstack-query/optimistic"; import { optimisticReads } from "@rspc/tanstack-query/solid"; export const api = createTanstackQueryUtils(createClient({ transport: httpTransport({ url: "/rpc" }) }), { optimistic: optimistic() }); export { optimisticReads };`,
    forbid: NO_FRESHNESS,
  },
  {
    name: "tq/freshness+react",
    code: `${C} import { subscriptions } from "@rspc/client/sse"; import { freshness } from "@rspc/tanstack-query/freshness"; import { createRspcContext, useChangeFeed } from "@rspc/tanstack-query/react"; export const ctx = createRspcContext(); export const eng = freshness({ singleFlight: true }); export const c = createClient({ transport: httpTransport({ url: "/rpc", subscriptions: subscriptions() }) }); export { useChangeFeed };`,
    forbid: [],
  },
  {
    name: "tq/freshness+solid",
    code: `${C} import { subscriptions } from "@rspc/client/sse"; import { createTanstackQueryUtils } from "@rspc/tanstack-query"; import { freshness } from "@rspc/tanstack-query/freshness"; import { createChangeFeed } from "@rspc/tanstack-query/solid"; export const api = createTanstackQueryUtils(createClient({ transport: httpTransport({ url: "/rpc", subscriptions: subscriptions() }) }), { freshness: freshness({ singleFlight: true }) }); export { createChangeFeed };`,
    forbid: [],
  },
  {
    name: "tauri/client",
    code: `import { createClient } from "@rspc/client"; import { tauriTransport } from "@rspc/tauri"; export const c = createClient({ transport: tauriTransport() });`,
    forbid: NO_SSE,
  },
];

const failures = [];
const checkDist = (pkg, allowed, re, label, expectCount) => {
  let found = 0;
  for (const file of readdirSync(resolve(ROOT, `packages/${pkg}/dist`))) {
    if (!file.endsWith(".js")) continue;
    const hit = re.test(readFileSync(resolve(ROOT, `packages/${pkg}/dist`, file), "utf8"));
    if (file === allowed) found += hit ? 1 : 0;
    else if (hit) failures.push(`packages/${pkg}/dist/${file} contains ${label}`);
  }
  if (expectCount !== undefined && found !== expectCount) {
    failures.push(`Expected ${label} in ${expectCount} chunk, found ${found}`);
  }
};
checkDist("client", "sse.js", /createSseParser/, "SSE parser code", 1);
checkDist(
  "tanstack-query",
  "freshness.js",
  /transitionScope|acquireSharedChangeFeed/,
  "freshness machine code",
  1,
);

const budgets = JSON.parse(readFileSync(resolve(ROOT, "scripts/bundle-budgets.json"), "utf8"));
console.log(
  "\nScenario               Raw (B)   Gzip (B)  Budget (B)  Headroom   Status\n" + "-".repeat(72),
);

for (const { name, code, forbid, ext = [] } of SCENARIOS) {
  const out = await build({
    stdin: { contents: code, resolveDir: ROOT, loader: "ts" },
    bundle: true,
    write: false,
    minify: true,
    treeShaking: true,
    format: "esm",
    target: "es2022",
    platform: "browser",
    metafile: true,
    external: [...EXTERNAL, ...ext],
    alias: ALIAS,
  });
  const raw = out.outputFiles[0].contents.byteLength;
  const gzip = gzipSync(out.outputFiles[0].contents, { level: 9 }).byteLength;
  const inputs = Object.keys(out.metafile.inputs);
  // Only consumers that opt in to optimistic writes should ship the engine.
  const hasEngine = Object.values(out.metafile.outputs).some((output) =>
    Object.entries(output.inputs).some(
      ([path, input]) => path.includes("tanstack-query/dist/optimistic") && input.bytesInOutput > 0,
    ),
  );
  if (hasEngine !== name.startsWith("tq/optimistic")) {
    failures.push(`${name}: optimistic engine ${hasEngine ? "leaked" : "missing"}`);
  }
  for (const mod of forbid) {
    const leaked = inputs.filter((p) => p.includes(mod));
    if (leaked.length) failures.push(`${name}: forbidden module "${mod}" via ${leaked.join(", ")}`);
  }
  const max = budgets[name]?.maxGzipBytes ?? 0;
  const ok = max > 0 && gzip <= max;
  if (!ok) failures.push(`${name}: gzip ${gzip} B exceeds budget ${max} B`);
  console.log(
    `${name.padEnd(22)} ${String(raw).padStart(7)}   ${String(gzip).padStart(8)}  ${String(max).padStart(10)}  ${`${max - gzip >= 0 ? "+" : ""}${max - gzip} B`.padStart(9)}  ${ok ? "OK" : "FAIL"}`,
  );
}

if (failures.length) {
  console.error("\nBundle check FAILED:\n" + failures.map((f) => `  - ${f}`).join("\n"));
  process.exit(1);
}
console.log("\nAll bundle budgets and module-exclusion invariants passed.");
