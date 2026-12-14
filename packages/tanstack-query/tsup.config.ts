import { defineConfig } from "tsup";

export default defineConfig([
	{
		entry: ["src/index.ts"],
		format: ["esm", "cjs"],
		dts: true,
		splitting: false,
		clean: true,
		sourcemap: true,
		external: ["@rspc/client", "@tanstack/query-core"],
	},
	{
		entry: ["src/react.ts"],
		format: ["esm", "cjs"],
		dts: true,
		splitting: false,
		clean: false,
		sourcemap: true,
		external: ["@rspc/client", "@tanstack/query-core", "react"],
		banner: {
			js: '"use client";',
		},
	},
	{
		entry: ["src/solid.ts"],
		format: ["esm", "cjs"],
		dts: true,
		splitting: false,
		clean: false,
		sourcemap: true,
		external: ["@rspc/client", "@tanstack/query-core", "solid-js"],
	},
]);
