/// <reference types="node" />
import { type ChildProcess, execFileSync, spawn } from "node:child_process";
import { resolve } from "node:path";

import { afterAll, beforeAll } from "vitest";

const repoRoot = resolve(import.meta.dirname, "../../..");

function resolveTargetDir(): string {
  if (process.env.CARGO_TARGET_DIR) {
    return resolve(repoRoot, process.env.CARGO_TARGET_DIR);
  }
  const raw = execFileSync("cargo", ["metadata", "--format-version", "1", "--no-deps"], {
    cwd: repoRoot,
    encoding: "utf8",
  });
  const parsed = JSON.parse(raw) as { target_directory: string };
  return parsed.target_directory;
}

/** Build and run one Rust test server per suite. Its first stdout line signals readiness. */
export function setupRustServer({
  packageName,
  features,
  target = "--bin",
  binary = packageName,
  label = binary,
  timeoutMs = 10_000,
  onReady,
}: {
  packageName: string;
  features?: string;
  target?: "--example" | "--bin";
  binary?: string;
  label?: string;
  timeoutMs?: number;
  onReady?: (line: string) => void;
}) {
  const server = { url: "" };
  let serverProc: ChildProcess | undefined;

  beforeAll(async () => {
    const args = ["build", "-p", packageName, target, binary];
    if (features) args.push("--features", features);
    execFileSync("cargo", args, {
      cwd: repoRoot,
      stdio: "inherit",
    });

    const ext = process.platform === "win32" ? ".exe" : "";
    const dir = target === "--example" ? "debug/examples" : "debug";
    const bin = resolve(resolveTargetDir(), dir, binary + ext);
    // Keep stdin piped so closing it (or parent exit) signals the server to exit cleanly.
    const proc = spawn(bin, [], {
      cwd: repoRoot,
      stdio: ["pipe", "pipe", "inherit"],
    });

    serverProc = proc;
    const line = await new Promise<string>((resolveLine, reject) => {
      let buf = "";
      const timer = setTimeout(
        () => reject(new Error(`timed out waiting for ${label}`)),
        timeoutMs,
      );
      proc.stdout.on("data", (chunk: Buffer) => {
        buf += chunk.toString("utf8");
        const nl = buf.indexOf("\n");
        if (nl !== -1) {
          clearTimeout(timer);
          resolveLine(buf.slice(0, nl).trim());
        }
      });
      proc.once("exit", (code) => {
        clearTimeout(timer);
        reject(new Error(`${label} exited early with code ${code}`));
      });
    });
    if (onReady) onReady(line);
    else server.url = line;
  }, 180_000);

  afterAll(() => {
    serverProc?.stdin?.end();
    serverProc?.kill("SIGTERM");
    serverProc = undefined;
  });
  return server;
}
