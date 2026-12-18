#!/usr/bin/env node
/**
 * Measures real consumer bundle sizes (esbuild minified + gzip level 9) across
 * @rspc/client, @rspc/tanstack-query, and @rspc/tauri entry tiers, enforces
 * gzip byte budgets from `scripts/bundle-budgets.json`, and asserts tree-shaking
 * module exclusions via esbuild metafiles.
 *
 * Usage:
 *   node scripts/bundle-size.mjs          # verify budgets + module exclusions
 *   node scripts/bundle-size.mjs --write  # also update bundle-sizes.json
 */

import { readdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { gzipSync } from "node:zlib";

import { build } from "esbuild";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const BUDGETS_PATH = resolve(ROOT, "scripts/bundle-budgets.json");
const SNAPSHOT_PATH = resolve(ROOT, "bundle-sizes.json");
const WRITE = process.argv.includes("--write");

const EXTERNAL = [
  "@tanstack/query-core",
  "@tanstack/react-query",
  "@tauri-apps/api",
  "@tauri-apps/api/*",
  "react",
  "react/jsx-runtime",
  "solid-js",
];

const NO_SSE = ["eventsource-parser", "packages/client/dist/sse.js"];
const NO_FRESHNESS = [
  ...NO_SSE,
  "packages/tanstack-query/dist/freshness.js",
  "freshness-machine",
  "invalidation",
];

const SCENARIOS = [
  {
    name: "client/unary",
    code: `import { createClient, httpTransport } from "@rspc/client"; export const c = createClient({ transport: httpTransport({ url: "/rpc" }) });`,
    forbid: NO_SSE,
  },
  {
    name: "client/subscriptions",
    code: `import { createClient, httpTransport } from "@rspc/client"; import { subscriptions } from "@rspc/client/sse"; export const c = createClient({ transport: httpTransport({ url: "/rpc", subscriptions: subscriptions() }) });`,
    forbid: [],
  },
  {
    name: "client/change-feed",
    code: `import { createClient, httpTransport } from "@rspc/client"; import { changeFeed } from "@rspc/client/sse"; export const c = createClient({ transport: httpTransport({ url: "/rpc", changeFeed: changeFeed() }) });`,
    forbid: [],
  },
  {
    name: "client/full",
    code: `import { createClient, httpTransport } from "@rspc/client"; import { changeFeed, subscriptions } from "@rspc/client/sse"; export const c = createClient({ transport: httpTransport({ url: "/rpc", subscriptions: subscriptions(), changeFeed: changeFeed() }) });`,
    forbid: [],
  },
  {
    name: "tq/plain-only",
    code: `export { createTanstackQueryUtils } from "@rspc/tanstack-query";`,
    extraExternal: ["@rspc/client"],
    forbid: NO_FRESHNESS,
  },
  {
    name: "tq/plain",
    code: `import { createClient, httpTransport } from "@rspc/client"; import { createTanstackQueryUtils } from "@rspc/tanstack-query"; export const api = createTanstackQueryUtils(createClient({ transport: httpTransport({ url: "/rpc" }) }));`,
    forbid: NO_FRESHNESS,
  },
  {
    name: "tq/plain+react",
    code: `import { createClient, httpTransport } from "@rspc/client"; import { createRspcContext } from "@rspc/tanstack-query/react"; export const ctx = createRspcContext(); export const c = createClient({ transport: httpTransport({ url: "/rpc" }) });`,
    forbid: NO_FRESHNESS,
  },
  {
    name: "tq/plain+solid",
    code: `import { createClient, httpTransport } from "@rspc/client"; import { createTanstackQueryUtils } from "@rspc/tanstack-query"; import { createSubscription } from "@rspc/tanstack-query/solid"; export const api = createTanstackQueryUtils(createClient({ transport: httpTransport({ url: "/rpc" }) })); export { createSubscription };`,
    forbid: NO_FRESHNESS,
  },
  {
    name: "tq/freshness+react",
    code: `import { createClient, httpTransport } from "@rspc/client"; import { changeFeed } from "@rspc/client/sse"; import { freshness } from "@rspc/tanstack-query/freshness"; import { createRspcContext, useChangeFeed } from "@rspc/tanstack-query/react"; export const ctx = createRspcContext(); export const eng = freshness({ singleFlight: true }); export const c = createClient({ transport: httpTransport({ url: "/rpc", changeFeed: changeFeed() }) }); export { useChangeFeed };`,
    forbid: [],
  },
  {
    name: "tq/freshness+solid",
    code: `import { createClient, httpTransport } from "@rspc/client"; import { changeFeed } from "@rspc/client/sse"; import { createTanstackQueryUtils } from "@rspc/tanstack-query"; import { freshness } from "@rspc/tanstack-query/freshness"; import { createChangeFeed } from "@rspc/tanstack-query/solid"; export const api = createTanstackQueryUtils(createClient({ transport: httpTransport({ url: "/rpc", changeFeed: changeFeed() }) }), { freshness: freshness({ singleFlight: true }) }); export { createChangeFeed };`,
    forbid: [],
  },
  {
    name: "tauri/client",
    code: `import { createClient } from "@rspc/client"; import { tauriTransport } from "@rspc/tauri"; export const c = createClient({ transport: tauriTransport() });`,
    forbid: NO_SSE,
  },
];

function assertDistIsolation() {
  const errors = [];
  const clientDist = resolve(ROOT, "packages/client/dist");
  for (const file of readdirSync(clientDist)) {
    if (!file.endsWith(".js") || file === "sse.js") continue;
    const src = readFileSync(resolve(clientDist, file), "utf8");
    if (src.includes("eventsource-parser") || src.includes("createParser")) {
      errors.push(`packages/client/dist/${file} unexpectedly contains SSE parser code`);
    }
  }

  const tqDist = resolve(ROOT, "packages/tanstack-query/dist");
  let freshnessChunks = 0;
  for (const file of readdirSync(tqDist)) {
    if (!file.endsWith(".js")) continue;
    const src = readFileSync(resolve(tqDist, file), "utf8");
    const hasMachine = src.includes("transitionScope") || src.includes("acquireSharedChangeFeed");
    if (file === "freshness.js") {
      if (hasMachine) freshnessChunks++;
    } else if (hasMachine) {
      errors.push(
        `packages/tanstack-query/dist/${file} unexpectedly contains freshness machine code`,
      );
    }
  }
  if (freshnessChunks !== 1) {
    errors.push(
      `Expected freshness engine in exactly 1 chunk (dist/freshness.js), found ${freshnessChunks}`,
    );
  }
  return errors;
}

const budgets = JSON.parse(readFileSync(BUDGETS_PATH, "utf8"));
const failures = assertDistIsolation();
const results = {};

console.log("\nScenario               Raw (B)   Gzip (B)  Budget (B)  Headroom   Status");
console.log("------------------------------------------------------------------------");

for (const scenario of SCENARIOS) {
  const out = await build({
    stdin: {
      contents: scenario.code,
      resolveDir: ROOT,
      loader: "ts",
    },
    bundle: true,
    write: false,
    minify: true,
    treeShaking: true,
    format: "esm",
    target: "es2022",
    platform: "browser",
    metafile: true,
    external: [...EXTERNAL, ...(scenario.extraExternal ?? [])],
    alias: {
      "@rspc/client/sse": resolve(ROOT, "packages/client/dist/sse.js"),
      "@rspc/client": resolve(ROOT, "packages/client/dist/index.js"),
      "@rspc/tanstack-query/freshness": resolve(ROOT, "packages/tanstack-query/dist/freshness.js"),
      "@rspc/tanstack-query/react": resolve(ROOT, "packages/tanstack-query/dist/react.js"),
      "@rspc/tanstack-query/solid": resolve(ROOT, "packages/tanstack-query/dist/solid.js"),
      "@rspc/tanstack-query": resolve(ROOT, "packages/tanstack-query/dist/index.js"),
      "@rspc/tauri": resolve(ROOT, "packages/tauri/dist/index.js"),
    },
  });

  const bytes = out.outputFiles[0].contents;
  const rawBytes = bytes.byteLength;
  const gzipBytes = gzipSync(bytes, { level: 9 }).byteLength;
  const inputs = Object.keys(out.metafile.inputs);

  for (const forbidden of scenario.forbid) {
    const leaked = inputs.filter((p) => p.includes(forbidden));
    if (leaked.length > 0) {
      failures.push(
        `${scenario.name}: forbidden module "${forbidden}" pulled in via ${leaked.join(", ")}`,
      );
    }
  }

  const budget = budgets[scenario.name];
  if (!budget || typeof budget.maxGzipBytes !== "number") {
    failures.push(`${scenario.name}: missing budget entry in scripts/bundle-budgets.json`);
  }
  const maxGzip = budget?.maxGzipBytes ?? 0;
  const ok = maxGzip > 0 && gzipBytes <= maxGzip;
  if (!ok) {
    failures.push(`${scenario.name}: gzip ${gzipBytes} B exceeds budget ${maxGzip} B`);
  }
  const headroom = maxGzip - gzipBytes;
  console.log(
    `${scenario.name.padEnd(22)} ${String(rawBytes).padStart(7)}   ${String(gzipBytes).padStart(8)}  ${String(maxGzip).padStart(10)}  ${`${headroom >= 0 ? "+" : ""}${headroom} B`.padStart(9)}  ${ok ? "OK" : "FAIL"}`,
  );

  results[scenario.name] = { rawBytes, gzipBytes, maxGzipBytes: maxGzip };
}

if (WRITE) {
  writeFileSync(SNAPSHOT_PATH, `${JSON.stringify(results, null, 2)}\n`, "utf8");
  console.log(`\nWrote ${SNAPSHOT_PATH}`);
}

if (failures.length > 0) {
  console.error("\nBundle size / isolation check FAILED:");
  for (const f of failures) console.error(`  - ${f}`);
  process.exit(1);
}
console.log("\nAll bundle budgets and module-exclusion invariants passed.");
