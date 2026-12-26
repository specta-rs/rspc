import {
  isRspcError,
  RspcDomainError,
  RspcFrameworkError,
  RspcMiddlewareError,
  withContext,
} from "@rspc/client";
import { MutationObserver, onlineManager, QueryClient } from "@tanstack/react-query";
import { afterEach, describe, expect, it, vi } from "vitest";

import { setupRustServer } from "../../../../packages/client/test/rust-server";
import type { AppError, WorkOsAuthError } from "./bindings";
import { createWorkOsRspc } from "./rspc";
import { dropPausedWrites, type WorkOsAuthLike, workosContext } from "./workos-auth";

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

let harness: HarnessInfo;
setupRustServer({
  packageName: "example-auth-workos",
  target: "--bin",
  binary: "workos_e2e_harness",
  label: "WorkOS e2e_harness",
  timeoutMs: 60_000,
  onReady(line) {
    harness = JSON.parse(line) as HarnessInfo;
  },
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
    if (!isRspcError<AppError, WorkOsAuthError>(err) || !(err instanceof expected)) throw err;
    return err;
  }
  return expect.unreachable(message);
}

afterEach(() => {
  onlineManager.setOnline(true);
  vi.restoreAllMocks();
});

describe("E2E: WorkOS AuthKit RS256 JWKS + Multi-Key CallContext + RBAC + TanStack Query", () => {
  it("verifies WorkOS JWTs, enforces RBAC permissions and org matching, rotates keys, and isolates workspace caches", async () => {
    const { client, rspc } = createWorkOsRspc(harness.url);
    const queryClient = new QueryClient();

    // 1. Public procedure requires no context.
    expect(await client.public.status.query()).toBe("ok");

    // 2. Optional auth: anonymous vs signed-in admin cached independently.
    const anonCatalog = await queryClient.fetchQuery(
      withContext(rspc, { workosAuth: null }).catalog.list.queryOptions(),
    );
    expect(anonCatalog).toEqual({ viewer_id: null, tier: "anonymous" });

    // What `workosContext(useAuth())` returns for a signed-in user.
    const signedIn = (
      id: string,
      getAccessToken: () => Promise<string>,
      organizationId?: string,
    ) => {
      const auth = workosContext({
        isLoading: false,
        user: { id },
        organizationId,
        getAccessToken,
      });
      if (!auth) throw new Error("expected a signed-in user");
      return { workosAuth: auth };
    };
    const [acme, beta] = [{ organization: "org_01ACME" }, { organization: "org_01BETA" }];
    let aliceOrgAToken = harness.tokens.aliceAdminOrgA;
    const aliceA = signedIn("user_01ALICE", async () => aliceOrgAToken, "org_01ACME");
    const aliceB = signedIn(
      "user_01ALICE",
      async () => harness.tokens.aliceAdminOrgB,
      "org_01BETA",
    );
    const bob = signedIn("user_01BOB", async () => harness.tokens.bobReadonlyOrgA, "org_01ACME");

    const session = withContext(rspc, aliceA);
    const workspace = withContext(session, acme);
    const betaWorkspace = withContext(rspc, { ...aliceB, ...beta });
    expect(workspace.public.status.queryKey()).toEqual(rspc.public.status.queryKey());
    expect(workspace.me.session.queryKey()).toEqual(session.me.session.queryKey());

    const adminCatalog = await queryClient.fetchQuery(workspace.catalog.list.queryOptions());
    expect(adminCatalog).toEqual({ viewer_id: "user_01ALICE", tier: "admin" });

    // 3. Session query: org-scoped cache identity + token refresh without cache key thrashing.
    const sess1 = await queryClient.fetchQuery(session.me.session.queryOptions());
    expect(sess1.session_id).toBe("session_01ALICE_A");
    expect(sess1.org_id).toBe("org_01ACME");

    const sessOrgB = await queryClient.fetchQuery(betaWorkspace.me.session.queryOptions());
    expect(sessOrgB.org_id).toBe("org_01BETA");

    aliceOrgAToken = harness.tokens.aliceAdminOrgARefreshed;
    await queryClient.invalidateQueries(session.me.session.pathFilter());
    const sess2 = await queryClient.fetchQuery(workspace.me.session.queryOptions());
    expect(sess2.session_id).toBe("session_01ALICE_A_REFRESH");

    // 4. Two context keys (`workosAuth` + `organization`) + RBAC write permission!
    const create = (view: typeof betaWorkspace, name: string) =>
      new MutationObserver(queryClient, view.projects.create.mutationOptions()).mutate({ name });
    const projA = await create(workspace, "Acme Platform");
    expect(projA).toEqual({
      id: "proj_1",
      org_id: "org_01ACME",
      name: "Acme Platform",
      created_by: "user_01ALICE",
    });

    const projB = await create(betaWorkspace, "Beta Lab");
    expect(projB.org_id).toBe("org_01BETA");

    // Same user switching organizations gets completely isolated TanStack Query cache entries!
    const listA = await queryClient.fetchQuery(workspace.projects.list.queryOptions());
    const listB = await queryClient.fetchQuery(betaWorkspace.projects.list.queryOptions());
    expect(listA.map((p) => p.name)).toEqual(["Acme Platform"]);
    expect(listB.map((p) => p.name)).toEqual(["Beta Lab"]);

    // 5. WorkOS RBAC: Bob lacks `projects:write` -> 403 MissingPermission middleware error!
    const denied = await rejection(
      create(withContext(rspc, { ...bob, ...acme }), "Unauthorized"),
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
      withContext(client, { ...aliceA, ...beta }).projects.list.query(),
      RspcMiddlewareError<WorkOsAuthError>,
      "mismatched org header must fail with 403",
    );
    expect(mismatch.status).toBe(403);
    expect(mismatch.error).toEqual({ code: "OrganizationMismatch" });

    // 7. Invalid organization format -> 400 BadContext BEFORE ctx_fn, naming the key.
    const framework = await rejection(
      withContext(client, { ...aliceA, organization: "bad_org" }).projects.list.query(),
      RspcFrameworkError,
      "a malformed organization must fail with 400",
    );
    expect(framework).toMatchObject({
      code: "BadContext",
      reason: "invalid",
      key: "organization",
      status: 400,
    });

    // 8. Domain error (`EmptyProjectName`) stays cleanly separated on `kind === "domain"`.
    const domain = await rejection(
      create(workspace, "   "),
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
        withContext(
          client,
          signedIn(`u_${label}`, async () => token),
        ).me.session.query(),
        RspcMiddlewareError<WorkOsAuthError>,
        `${label} must fail`,
      );
      expect(rejected.status).toBe(401);
      expect(rejected.error.code).toBe(expectedCode);
    }

    // 10. Key rotation: publish `workos-key-2` -> automatic JWKS refresh on kid miss!
    await fetch(harness.rotateUrl, { method: "POST" });
    const rotated = signedIn("user_01ALICE", async () => harness.tokens.aliceRotated);
    const rotatedSess = await withContext(client, rotated).me.session.query();
    expect(rotatedSess.session_id).toBe("session_01ALICE_ROT");

    // 11. Multi-key authenticated SSE subscription.
    const events: string[] = [];
    await new Promise<void>((resolveSub, rejectSub) => {
      withContext(client, { ...aliceA, ...acme }).projects.events.subscribe(2, {
        onData: (ev) => events.push(ev),
        onComplete: () => resolveSub(),
        onError: (e) => rejectSub(e),
      });
    });
    expect(events).toEqual(["org_01ACME:user_01ALICE:event-0", "org_01ACME:user_01ALICE:event-1"]);
  });

  it("sends a paused write only while the session that issued it is still active", async () => {
    const { rspc } = createWorkOsRspc(harness.url);
    const signedIn = (id: string, token: string): WorkOsAuthLike => ({
      isLoading: false,
      user: { id },
      organizationId: "org_01ACME",
      getAccessToken: async () => token,
    });
    const alice = signedIn("user_01ALICE", harness.tokens.aliceAdminOrgA);
    const bob = signedIn("user_01BOB", harness.tokens.bobReadonlyOrgA);
    const signedOut: WorkOsAuthLike = { ...alice, user: null };
    let current = alice;
    const queryClient = new QueryClient();
    const requests = vi.spyOn(globalThis, "fetch");
    const pause = async () => {
      current = alice;
      onlineManager.setOnline(false);
      const api = withContext(rspc, {
        workosAuth: workosContext(alice, () => current),
        organization: "org_01ACME",
      });
      const observer = new MutationObserver(queryClient, api.projects.create.mutationOptions());
      const write = observer.mutate({ name: "Written offline" }).then(
        ({ created_by }) => created_by,
        (error) => error,
      );
      await vi.waitFor(() => expect(observer.getCurrentResult().isPaused).toBe(true));
      return { write };
    };
    const reconnect = async () => {
      onlineManager.setOnline(true);
      await queryClient.resumePausedMutations();
    };

    // Still Alice: the write goes out as hers.
    const resumed = await pause();
    await reconnect();
    expect(await resumed.write).toBe("user_01ALICE");
    expect(requests).toHaveBeenCalledOnce();

    // Bob took over the tab. AuthKit would now hand out his token.
    requests.mockClear();
    const switched = await pause();
    current = bob;
    await reconnect();
    expect(await switched.write).toMatchObject({ write: "rejected", code: "BadContext" });

    // On sign-out the app drops what is still waiting, so nothing is left to resume.
    await pause();
    expect(queryClient.isMutating()).toBe(1);
    current = signedOut;
    dropPausedWrites(queryClient);
    expect(queryClient.isMutating()).toBe(0);
    await reconnect();
    expect(requests).not.toHaveBeenCalled();
  });
});
