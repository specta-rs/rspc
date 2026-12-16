import { execFileSync, spawn } from "node:child_process";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { run } from "./client.ts";

// Start the binary built by the export step so we can stop it directly.
const metadata = execFileSync("cargo", [
	"metadata",
	"--no-deps",
	"--format-version",
	"1",
]);
const binary = join(
	JSON.parse(metadata).target_directory,
	"debug",
	"rspc-starter",
);
const server = spawn(binary, {
	stdio: ["ignore", "pipe", "inherit"],
	timeout: 15_000,
});
const closed = new Promise((resolve) => server.once("close", resolve));
for (const signal of ["SIGINT", "SIGTERM"]) {
	process.once(signal, () => server.kill());
}

try {
	const lines = createInterface({ input: server.stdout });
	const { value: url } = await lines[Symbol.asyncIterator]().next();
	if (!url) throw new Error("Server exited before printing its URL");
	await run(url);
} finally {
	server.kill();
	await closed;
}
