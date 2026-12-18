import { defineConfig } from "tsdown";

export default defineConfig({
  entry: ["src/index.ts", "src/sse.ts"],
  format: ["esm"],
  // Runs in browsers, Node, Deno, Tauri, etc.
  platform: "neutral",
  dts: true,
  sourcemap: true,
  deps: {
    // Bundle `eventsource-parser` so `@rspc/client` ships with zero runtime dependencies.
    onlyBundle: ["eventsource-parser"],
  },
});
