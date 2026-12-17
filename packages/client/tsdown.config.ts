import { defineConfig } from "tsdown";

export default defineConfig({
  entry: ["src/index.ts"],
  format: ["esm", "cjs"],
  // Runs in browsers, Node, Deno, Tauri, etc. This also keeps the `.js`/`.cjs` extensions `exports` points at.
  platform: "neutral",
  dts: true,
  sourcemap: true,
  deps: {
    // `eventsource-parser` is ESM-only, so the CJS build can't `require` it on Node < 22.12 or in Jest.
    // Bundle it so both builds are self-contained.
    onlyBundle: ["eventsource-parser"],
  },
});
