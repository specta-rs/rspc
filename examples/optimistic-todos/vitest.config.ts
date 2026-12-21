import solid from "@solidjs/vite-plugin";
import { defineConfig } from "vitest/config";

// One project per framework: each compiles JSX its own way.
export default defineConfig({
  test: {
    projects: [
      {
        test: { name: "react", environment: "happy-dom", include: ["test/react.test.tsx"] },
      },
      {
        plugins: [solid()],
        // Solid resolves to its server build under Node, so load the browser build.
        resolve: { conditions: ["browser", "development"] },
        test: {
          name: "solid",
          environment: "happy-dom",
          include: ["test/solid.test.tsx"],
          server: { deps: { inline: [/solid-js/, /@solidjs/, /@tanstack\/solid-query/] } },
        },
      },
    ],
  },
});
