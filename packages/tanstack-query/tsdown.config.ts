import { defineConfig } from "tsdown";

export default defineConfig({
  entry: ["src/index.ts", "src/react.ts", "src/solid.ts"],
  format: ["esm", "cjs"],
  // Runs in browsers, Node, Deno, etc. This also keeps the `.js`/`.cjs` extensions `exports` points at.
  platform: "neutral",
  dts: true,
  sourcemap: true,
  // Mark the React entry as a client module for React Server Components.
  banner: ({ fileName }) => (fileName.startsWith("react.") ? { js: '"use client";' } : undefined),
});
