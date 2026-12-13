/// <reference types="node" />
import { type ChildProcess, execFileSync, spawn } from "node:child_process";
import { resolve } from "node:path";
import { afterAll, beforeAll } from "vitest";
import type { ContextHeaderValue } from "../src";

export type AuthError = { code: "Expired" } | { code: "Forbidden" };

export type ContextE2eProcedures = {
	ctx: {
		profile: {
			kind: "query";
			input: null;
			output: string;
			error: AppError;
			context: {
				auth: ContextHeaderValue<"auth">;
				tenant: ContextHeaderValue<"tenant"> | null;
			};
			middlewareError: AuthError;
		};
		update: {
			kind: "mutation";
			input: { name: string };
			output: string;
			error: AppError;
			context: { auth: ContextHeaderValue<"auth"> };
			middlewareError: AuthError;
		};
		stream: {
			kind: "subscription";
			input: number;
			output: string;
			error: AppError;
			context: { auth: ContextHeaderValue<"auth"> };
			middlewareError: AuthError;
		};
	};
};

export const e2eContextHeaders = {
	auth: "authorization",
	tenant: "x-tenant-id",
} as const;

export type AppError =
	| { code: "EmptyName" }
	| { code: "MidStream"; detail: { reason: string } };

type User = { id: number; name: string };
type Route<Kind, Input, Output> = {
	kind: Kind;
	input: Input;
	output: Output;
	error: AppError;
};

export type E2eProcedures = {
	whoami: Route<"query", null, string | null>;
	"space key": Route<"query", null, string>;
	panic: Route<"query", null, null>;
	missing: Route<"query", null, null>;
	users: {
		get: Route<"query", number, User>;
		create: Route<"mutation", { name: string }, User>;
	};
	events: {
		ticks: Route<"subscription", number, number>;
		error: Route<"subscription", null, number>;
		panic: Route<"subscription", null, number>;
		idle: Route<"subscription", null, number>;
		droppedCount: Route<"query", null, number>;
	};
};

const repoRoot = resolve(import.meta.dirname, "../../..");

function resolveTargetDir(): string {
	if (process.env.CARGO_TARGET_DIR) {
		return resolve(repoRoot, process.env.CARGO_TARGET_DIR);
	}
	const raw = execFileSync(
		"cargo",
		["metadata", "--format-version", "1", "--no-deps"],
		{ cwd: repoRoot, encoding: "utf8" },
	);
	const parsed = JSON.parse(raw) as { target_directory: string };
	return parsed.target_directory;
}

/** Register a fresh Axum server for the importing test suite. */
export function setupE2eServer() {
	let serverProc: ChildProcess | undefined;
	const server = { url: "" };

	beforeAll(async () => {
		execFileSync(
			"cargo",
			["build", "-p", "rspc-axum", "--example", "e2e_server"],
			{
				cwd: repoRoot,
				stdio: "inherit",
			},
		);

		const ext = process.platform === "win32" ? ".exe" : "";
		const bin = resolve(resolveTargetDir(), `debug/examples/e2e_server${ext}`);
		// Keep stdin piped so closing it (or parent exit) signals e2e_server to exit cleanly.
		const proc = spawn(bin, [], {
			cwd: repoRoot,
			stdio: ["pipe", "pipe", "inherit"],
		});

		serverProc = proc;
		server.url = await new Promise<string>((resolveUrl, rejectUrl) => {
			let buf = "";
			const timer = setTimeout(
				() => rejectUrl(new Error("timed out waiting for e2e_server")),
				10_000,
			);
			proc.stdout.on("data", (chunk: Buffer) => {
				buf += chunk.toString("utf8");
				const nl = buf.indexOf("\n");
				if (nl !== -1) {
					clearTimeout(timer);
					resolveUrl(buf.slice(0, nl).trim());
				}
			});
			proc.once("exit", (code) => {
				clearTimeout(timer);
				rejectUrl(new Error(`e2e_server exited early with code ${code}`));
			});
		});
	}, 180_000);

	afterAll(() => {
		serverProc?.stdin?.end();
		serverProc?.kill("SIGTERM");
		serverProc = undefined;
	});
	return server;
}
