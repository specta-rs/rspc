import { defineConfig } from "tsdown";

export default defineConfig({
  entry: ["src/index.ts"],
  format: ["esm", "cjs"],
  // Runs in browsers, Node, Deno, Tauri, etc. This also keeps the `.js`/`.cjs` extensions `exports` points at.
  platform: "neutral",
  dts: true,
  sourcemap: true,
});
