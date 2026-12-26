import { defineConfig } from "tsdown";

export default defineConfig({
  entry: ["src/index.ts", "src/freshness.ts", "src/optimistic.ts", "src/react.ts", "src/solid.ts"],
  format: ["esm"],
  // Runs in browsers, Node, Deno, etc.
  platform: "neutral",
  dts: true,
  sourcemap: true,
  // Mark the React entry as a client module for React Server Components.
  banner: ({ fileName }) => (fileName.startsWith("react.") ? { js: '"use client";' } : undefined),
});
