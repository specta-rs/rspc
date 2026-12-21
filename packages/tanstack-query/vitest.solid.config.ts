import { defineConfig } from "vitest/config";

// Solid resolves to its no-op server build under Node, so load the browser build for reactivity.
export default defineConfig({
  resolve: { conditions: ["browser", "development"] },
  ssr: { resolve: { conditions: ["browser", "development"] } },
  test: {
    include: ["src/solid.test.ts", "src/solid-pending-view.test.ts"],
    server: { deps: { inline: [/solid-js/] } },
  },
});
