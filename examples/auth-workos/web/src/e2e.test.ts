/// <reference types="node" />
import { type ChildProcess, execFileSync, spawn } from "node:child_process";
import { resolve } from "node:path";
import {
	isRspcError,
	RspcDomainError,
	RspcFrameworkError,
	RspcMiddlewareError,
} from "@rspc/client";
import { MutationObserver, QueryClient } from "@tanstack/react-query";
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import type { AppError, WorkOsAuthError } from "./bindings";
import { createWorkOsRspc } from "./rspc";
import { workosAuthContext, workosOrgContext } from "./workos-auth";

interface HarnessInfo {
	url: string;
	rotateUrl: string;
	tokens: {
		aliceAdminOrgA: string;
		aliceAdminOrgARefreshed: string;
		aliceAdminOrgB: string;
		aliceRotated: string;
		bobReadonlyOrgA: string;
		expired: string;
		wrongSig: string;
	};
}

const repoRoot = resolve(import.meta.dirname, "../../../..");
let harnessProc: ChildProcess | undefined;
let harness: HarnessInfo;

function resolveTargetDir(): string {
	if (process.env.CARGO_TARGET_DIR) {
		return resolve(repoRoot, process.env.CARGO_TARGET_DIR);
	}
	const raw = execFileSync(
		"cargo",
		["metadata", "--format-version", "1", "--no-deps"],
		{ cwd: repoRoot, encoding: "utf8" },
	);
	return (JSON.parse(raw) as { target_directory: string }).target_directory;
}

beforeAll(async () => {
	execFileSync(
		"cargo",
		["build", "-p", "example-auth-workos", "--bin", "workos_e2e_harness"],
		{ cwd: repoRoot, stdio: "inherit" },
	);

	const ext = process.platform === "win32" ? ".exe" : "";
	const bin = resolve(resolveTargetDir(), `debug/workos_e2e_harness${ext}`);
	const proc = spawn(bin, [], {
		cwd: repoRoot,
		stdio: ["pipe", "pipe", "inherit"],
	});

	harnessProc = proc;
	harness = await new Promise<HarnessInfo>((resolveInfo, rejectInfo) => {
		let buf = "";
		const timer = setTimeout(
			() => rejectInfo(new Error("timed out waiting for WorkOS e2e_harness")),
			60_000,
		);
		proc.stdout.on("data", (chunk: Buffer) => {
			buf += chunk.toString("utf8");
			const nl = buf.indexOf("\n");
			if (nl !== -1) {
				clearTimeout(timer);
				resolveInfo(JSON.parse(buf.slice(0, nl).trim()) as HarnessInfo);
			}
		});
		proc.once("exit", (code) => {
			clearTimeout(timer);
			rejectInfo(
				new Error(`WorkOS e2e_harness exited early with code ${code}`),
			);
		});
	});
}, 180_000);

afterAll(() => {
	harnessProc?.stdin?.end();
	harnessProc?.kill("SIGTERM");
	harnessProc = undefined;
});

async function rejection<T extends Error>(
	call: Promise<unknown>,
	expected: new (...args: never[]) => T,
	message: string,
): Promise<T> {
	try {
		await call;
	} catch (err) {
		expect(err).toBeInstanceOf(expected);
		if (
			!isRspcError<AppError, WorkOsAuthError>(err) ||
			!(err instanceof expected)
		)
			throw err;
		return err;
	}
	return expect.unreachable(message);
}

describe("E2E: WorkOS AuthKit RS256 JWKS + Multi-Key ContextHeader + RBAC + TanStack Query", () => {
	it("verifies WorkOS JWTs, enforces RBAC permissions and org matching, rotates keys, and isolates workspace caches", async () => {
		const { client, rspc } = createWorkOsRspc(harness.url);
		const queryClient = new QueryClient();

		// 1. Public procedure requires no context.
		expect(await client.public.status.query()).toBe("ok");

		// 2. Optional auth: anonymous vs signed-in admin cached independently.
		const anonCatalog = await queryClient.fetchQuery(
			rspc.catalog.list.queryOptions({ context: { workosAuth: null } }),
		);
		expect(anonCatalog).toEqual({ viewer_id: null, tier: "anonymous" });

		let aliceOrgAToken = harness.tokens.aliceAdminOrgA;
		const aliceOrgAAuth = workosAuthContext(
			"user_01ALICE",
			async () => aliceOrgAToken,
			"org_01ACME",
		);
		const aliceOrgBAuth = workosAuthContext(
			"user_01ALICE",
			async () => harness.tokens.aliceAdminOrgB,
			"org_01BETA",
		);
		const bobReadonlyAuth = workosAuthContext(
			"user_01BOB",
			async () => harness.tokens.bobReadonlyOrgA,
			"org_01ACME",
		);
		const orgA = workosOrgContext("org_01ACME");
		const orgB = workosOrgContext("org_01BETA");

		const acme = { workosAuth: aliceOrgAAuth, organization: orgA };
		const beta = { workosAuth: aliceOrgBAuth, organization: orgB };
		const fetchSession = (workosAuth: typeof aliceOrgAAuth) =>
			queryClient.fetchQuery(
				rspc.me.session.queryOptions({ context: { workosAuth } }),
			);

		const adminCatalog = await queryClient.fetchQuery(
			rspc.catalog.list.queryOptions({
				context: { workosAuth: aliceOrgAAuth },
			}),
		);
		expect(adminCatalog).toEqual({ viewer_id: "user_01ALICE", tier: "admin" });

		// 3. Session query: org-scoped cache identity + token refresh without cache key thrashing.
		const sess1 = await fetchSession(aliceOrgAAuth);
		expect(sess1.session_id).toBe("session_01ALICE_A");
		expect(sess1.org_id).toBe("org_01ACME");

		const sessOrgB = await fetchSession(aliceOrgBAuth);
		expect(sessOrgB.org_id).toBe("org_01BETA");

		aliceOrgAToken = harness.tokens.aliceAdminOrgARefreshed;
		await queryClient.invalidateQueries(rspc.me.session.pathFilter());
		const sess2 = await fetchSession(aliceOrgAAuth);
		expect(sess2.session_id).toBe("session_01ALICE_A_REFRESH");

		// 4. Multi-key ContextHeader (`workosAuth` + `organization`) + RBAC write permission!
		const createMut = new MutationObserver(
			queryClient,
			rspc.projects.create.mutationOptions(),
		);
		const projA = await createMut.mutate({
			input: { name: "Acme Platform" },
			context: acme,
		});
		expect(projA).toEqual({
			id: "proj_1",
			org_id: "org_01ACME",
			name: "Acme Platform",
			created_by: "user_01ALICE",
		});

		const projB = await createMut.mutate({
			input: { name: "Beta Lab" },
			context: beta,
		});
		expect(projB.org_id).toBe("org_01BETA");

		// Same user switching organizations gets completely isolated TanStack Query cache entries!
		const listA = await queryClient.fetchQuery(
			rspc.projects.list.queryOptions({ context: acme }),
		);
		const listB = await queryClient.fetchQuery(
			rspc.projects.list.queryOptions({ context: beta }),
		);
		expect(listA.map((p) => p.name)).toEqual(["Acme Platform"]);
		expect(listB.map((p) => p.name)).toEqual(["Beta Lab"]);

		// 5. WorkOS RBAC: Bob lacks `projects:write` -> 403 MissingPermission middleware error!
		const denied = await rejection(
			createMut.mutate({
				input: { name: "Unauthorized" },
				context: { workosAuth: bobReadonlyAuth, organization: orgA },
			}),
			RspcMiddlewareError<WorkOsAuthError>,
			"viewer without projects:write must fail with 403",
		);
		expect(denied.status).toBe(403);
		expect(denied.error).toEqual({
			code: "MissingPermission",
			detail: { permission: "projects:write" },
		});

		// 6. Org mismatch: Alice's org_A JWT paired with org_B header -> 403 OrganizationMismatch!
		const mismatch = await rejection(
			client.projects.list.query(null, {
				context: { workosAuth: aliceOrgAAuth, organization: orgB },
			}),
			RspcMiddlewareError<WorkOsAuthError>,
			"mismatched org header must fail with 403",
		);
		expect(mismatch.status).toBe(403);
		expect(mismatch.error).toEqual({ code: "OrganizationMismatch" });

		// 7. Invalid `x-organization-id` format -> 400 ContextHeader BEFORE ctx_fn!
		const framework = await rejection(
			client.projects.list.query(null, {
				context: {
					workosAuth: aliceOrgAAuth,
					organization: workosOrgContext("bad_org"),
				},
			}),
			RspcFrameworkError,
			"bad org header must fail with 400 ContextHeader",
		);
		expect(framework.code).toBe("ContextHeader");
		expect(framework.status).toBe(400);

		// 8. Domain error (`EmptyProjectName`) stays cleanly separated on `kind === "domain"`.
		const domain = await rejection(
			createMut.mutate({ input: { name: "   " }, context: acme }),
			RspcDomainError<AppError>,
			"blank name must fail with domain error",
		);
		expect(domain.error).toEqual({ code: "EmptyProjectName" });

		// 9. Expired & rogue-signed tokens -> 401 RspcMiddlewareError.
		for (const [label, token, expectedCode] of [
			["expired", harness.tokens.expired, "Expired"],
			["wrongSig", harness.tokens.wrongSig, "InvalidToken"],
		] as const) {
			const rejected = await rejection(
				client.me.session.query(null, {
					context: {
						workosAuth: workosAuthContext(`u_${label}`, async () => token),
					},
				}),
				RspcMiddlewareError<WorkOsAuthError>,
				`${label} must fail`,
			);
			expect(rejected.status).toBe(401);
			expect(rejected.error.code).toBe(expectedCode);
		}

		// 10. Key rotation: publish `workos-key-2` -> automatic JWKS refresh on kid miss!
		await fetch(harness.rotateUrl, { method: "POST" });
		const rotatedSess = await client.me.session.query(null, {
			context: {
				workosAuth: workosAuthContext(
					"user_01ALICE",
					async () => harness.tokens.aliceRotated,
				),
			},
		});
		expect(rotatedSess.session_id).toBe("session_01ALICE_ROT");

		// 11. Multi-key authenticated SSE subscription.
		const events: string[] = [];
		await new Promise<void>((resolveSub, rejectSub) => {
			client.projects.events.subscribe(2, {
				context: acme,
				onData: (ev) => events.push(ev),
				onComplete: () => resolveSub(),
				onError: (e) => rejectSub(e),
			});
		});
		expect(events).toEqual([
			"org_01ACME:user_01ALICE:event-0",
			"org_01ACME:user_01ALICE:event-1",
		]);
	});
});
