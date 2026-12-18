import {
  isRspcError,
  RspcDomainError,
  RspcFrameworkError,
  RspcMiddlewareError,
  withContext,
} from "@rspc/client";
import { createTanstackQueryUtils } from "@rspc/tanstack-query";
import { freshness } from "@rspc/tanstack-query/freshness";
import { MutationObserver, QueryClient, QueryObserver } from "@tanstack/react-query";
import { describe, expect, it, vi } from "vitest";

import { setupRustServer } from "../../../../packages/client/test/rust-server";
import type { AppError, ClerkAuthError } from "./bindings";
import { clerkAuthContext } from "./clerk-auth";
import { createClerkRspc } from "./rspc";

interface HarnessInfo {
  url: string;
  rotateUrl: string;
  tokens: {
    alice: string;
    aliceRefreshed: string;
    aliceOrg: string;
    aliceRotated: string;
    bob: string;
    expired: string;
    wrongAzp: string;
    wrongSig: string;
  };
}

let harness: HarnessInfo;
setupRustServer({
  packageName: "example-auth-clerk",
  target: "--bin",
  binary: "clerk_e2e_harness",
  label: "Clerk e2e_harness",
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
    if (!isRspcError<AppError, ClerkAuthError>(err) || !(err instanceof expected)) throw err;
    return err;
  }
  return expect.unreachable(message);
}

describe("E2E: Clerk RS256 JWKS + ContextHeader + TanStack Query", () => {
  it("verifies RS256 Clerk JWTs, enforces azp/expiry/org layers, handles key rotation, and isolates caches", async () => {
    const { client, rspc } = createClerkRspc(harness.url);
    const queryClient = new QueryClient();

    // 1. Public procedure requires no context.
    expect(await client.public.health.query()).toBe("ok");

    // 2. Optional auth: anonymous (`null`) vs signed-in Alice cached separately.
    const anonymous = createTanstackQueryUtils(withContext(client, { clerkAuth: null }), {
      freshness: freshness(),
    });
    const anonFeed = await queryClient.fetchQuery(anonymous.feed.list.queryOptions());
    expect(anonFeed).toEqual({
      viewer_id: null,
      items: ["Public announcement"],
    });

    let aliceToken = harness.tokens.alice;
    let tokenCalls = 0;
    const aliceAuth = clerkAuthContext("user_clerk_alice", async () => {
      tokenCalls += 1;
      return aliceToken;
    });
    const bobAuth = clerkAuthContext("user_clerk_bob", async () => harness.tokens.bob);

    const alice = { clerkAuth: aliceAuth };
    const bob = { clerkAuth: bobAuth };

    const aliceFeed = await queryClient.fetchQuery(rspc.feed.list.queryOptions({ context: alice }));
    expect(aliceFeed.viewer_id).toBe("user_clerk_alice");

    // 3. Required auth + multi-user cache isolation + token refresh without cache key thrash.
    const fetchProfile = (context: typeof alice) =>
      queryClient.fetchQuery(rspc.me.profile.queryOptions({ context }));
    const aliceProfile1 = await fetchProfile(alice);
    expect(aliceProfile1.user.user_id).toBe("user_clerk_alice");
    expect(aliceProfile1.user.session_id).toBe("sess_alice_1");

    const bobProfile = await fetchProfile(bob);
    expect(bobProfile.user.user_id).toBe("user_clerk_bob");

    // Rotate Clerk JWT while keeping same user ID -> same cache key, fresh token on refetch!
    aliceToken = harness.tokens.aliceRefreshed;
    await queryClient.invalidateQueries(rspc.me.profile.pathFilter());
    const aliceProfile2 = await fetchProfile(alice);
    expect(aliceProfile2.user.session_id).toBe("sess_alice_2");
    expect(tokenCalls).toBeGreaterThanOrEqual(3);

    await fetchProfile(bob);

    // 4. Mutation with `{ input, context }` + distinct domain error (`BioTooLong`).
    const updateBio = new MutationObserver(queryClient, rspc.me.updateBio.mutationOptions());
    const watch = (context: typeof alice) =>
      new QueryObserver(
        queryClient,
        rspc.me.profile.queryOptions({ context, staleTime: Infinity }),
      ).subscribe(() => {});
    const stopAlice = watch(alice);
    const stopBob = watch(bob);
    const calls = async () => (await fetch(new URL("/calls", harness.url))).json();
    await calls();
    const before = tokenCalls;
    const requests = vi.spyOn(globalThis, "fetch");
    const updated = await updateBio.mutate({
      input: "Building with rspc + Clerk",
      context: alice,
    });
    expect(requests).toHaveBeenCalledOnce();
    expect(requests.mock.calls[0]?.[1]?.method).toBe("POST");
    requests.mockRestore();
    expect(tokenCalls - before).toBe(1);
    const trace = await calls();
    expect(trace).toEqual([
      ["me.updateBio", expect.any(Number), null],
      ["me.profile", expect.any(Number), trace[0][1]],
    ]);
    stopAlice();
    stopBob();
    expect(updated.bio).toBe("Building with rspc + Clerk");
    const profileState = (context: typeof alice) =>
      queryClient.getQueryState(rspc.me.profile.queryKey({ context }));
    expect(profileState(alice)?.isInvalidated).toBe(false);
    expect(profileState(bob)?.isInvalidated).toBe(false);
    expect(profileState(alice)?.data).toEqual(updated);
    expect(profileState(bob)?.data).toEqual(bobProfile);

    const domain = await rejection(
      updateBio.mutate({ input: "x".repeat(200), context: alice }),
      RspcDomainError<AppError>,
      "bio > 160 chars must fail with domain error",
    );
    expect(domain.error).toEqual({ code: "BioTooLong", detail: { max: 160 } });
    expect(profileState(alice)?.isInvalidated).toBe(false);

    // 5. Composable org layer: missing org -> 403 OrganizationRequired; with org -> 200 OK.
    const missingOrg = await rejection(
      client.org.members.query(null, { context: alice }),
      RspcMiddlewareError<ClerkAuthError>,
      "session without org must fail with 403",
    );
    expect(missingOrg.status).toBe(403);
    expect(missingOrg.error).toEqual({ code: "OrganizationRequired" });

    const aliceOrgAuth = clerkAuthContext(
      "user_clerk_alice",
      async () => harness.tokens.aliceOrg,
      "org_clerk_acme",
    );
    const members = await client.org.members.query(null, {
      context: { clerkAuth: aliceOrgAuth },
    });
    expect(members).toEqual({
      org_id: "org_clerk_acme",
      requested_by: "user_clerk_alice",
      role: "org:admin",
      members: ["user_clerk_alice", "teammate@org_clerk_acme"],
    });

    // 6. Security rejections: expired JWT (401), wrong azp (403), forged signature (401), empty token (local ContextHeader).
    for (const [label, token, expectedStatus, expectedCode] of [
      ["expired", harness.tokens.expired, 401, "Expired"],
      ["wrongAzp", harness.tokens.wrongAzp, 403, "UnauthorizedParty"],
      ["wrongSig", harness.tokens.wrongSig, 401, "InvalidToken"],
    ] as const) {
      const rejected = await rejection(
        client.me.profile.query(null, {
          context: {
            clerkAuth: clerkAuthContext(`u_${label}`, async () => token),
          },
        }),
        RspcMiddlewareError<ClerkAuthError>,
        `${label} must be rejected`,
      );
      expect(rejected.status).toBe(expectedStatus);
      expect(rejected.error.code).toBe(expectedCode);
    }

    const framework = await rejection(
      client.me.profile.query(null, {
        context: {
          clerkAuth: clerkAuthContext("u_null", async () => null),
        },
      }),
      RspcFrameworkError,
      "null token must fail locally with ContextHeader",
    );
    expect(framework.code).toBe("ContextHeader");
    expect(framework.status).toBe(0);

    // 7. Key rotation: publish `clerk-key-2` on JWKS server -> verifier automatically refreshes cache on kid miss!
    await fetch(harness.rotateUrl, { method: "POST" });
    const rotatedProfile = await client.me.profile.query(null, {
      context: {
        clerkAuth: clerkAuthContext(
          "user_clerk_alice",
          async () => harness.tokens.aliceRotated,
          "org_clerk_acme",
        ),
      },
    });
    expect(rotatedProfile.user.session_id).toBe("sess_alice_rot");

    // 8. Authenticated SSE subscription streams items cleanly.
    const notifications: string[] = [];
    await new Promise<void>((resolveSub, rejectSub) => {
      client.me.notifications.subscribe(2, {
        context: alice,
        onData: (msg) => notifications.push(msg),
        onComplete: () => resolveSub(),
        onError: (e) => rejectSub(e),
      });
    });
    expect(notifications).toEqual([
      "notification-0-for-user_clerk_alice",
      "notification-1-for-user_clerk_alice",
    ]);
  });
});
