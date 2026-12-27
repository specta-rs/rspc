import {
  isRspcError,
  RspcDomainError,
  RspcFrameworkError,
  RspcMiddlewareError,
  withContext,
} from "@rspc/client";
import { MutationObserver, onlineManager, QueryClient, QueryObserver } from "@tanstack/react-query";
import { afterEach, describe, expect, it, vi } from "vitest";

import { setupRustServer } from "../../../../packages/client/test/rust-server";
import type { AppError, ClerkAuthError } from "./bindings";
import { type ClerkAuthLike, clerkContext, dropPausedWrites } from "./clerk-auth";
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

afterEach(() => {
  onlineManager.setOnline(true);
  vi.restoreAllMocks();
});

describe("E2E: Clerk RS256 JWKS + CallContext + TanStack Query", () => {
  it("verifies RS256 Clerk JWTs, enforces azp/expiry/org layers, handles key rotation, and isolates caches", async () => {
    const { client, rspc } = createClerkRspc(harness.url);
    const queryClient = new QueryClient();

    // 1. Public procedure requires no context.
    expect(await client.public.health.query()).toBe("ok");

    // 2. Optional auth: anonymous (`null`) vs signed-in Alice cached separately.
    const anonymous = withContext(rspc, { clerkAuth: null });
    const anonFeed = await queryClient.fetchQuery(anonymous.feed.list.queryOptions());
    expect(anonFeed).toEqual({
      viewer_id: null,
      items: ["Public announcement"],
    });

    let aliceToken = harness.tokens.alice;
    let tokenCalls = 0;
    // What `clerkContext(useAuth())` returns for a signed-in user.
    const signedIn = (id: string, getToken: () => Promise<string | null>) => {
      const auth = clerkContext({ isLoaded: true, userId: id, getToken });
      if (!auth) throw new Error("expected a signed-in user");
      return { clerkAuth: auth };
    };
    const as = (id: string, token: string | null) =>
      withContext(
        client,
        signedIn(id, async () => token),
      );
    const aliceAuth = signedIn("user_clerk_alice", async () => {
      tokenCalls += 1;
      return aliceToken;
    });
    const alice = withContext(rspc, aliceAuth);
    const bob = withContext(
      rspc,
      signedIn("user_clerk_bob", async () => harness.tokens.bob),
    );

    const aliceFeed = await queryClient.fetchQuery(alice.feed.list.queryOptions());
    expect(aliceFeed.viewer_id).toBe("user_clerk_alice");

    // 3. Required auth + multi-user cache isolation + token refresh without cache key thrash.
    const fetchProfile = (view: typeof alice) =>
      queryClient.fetchQuery(view.me.profile.queryOptions());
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

    // 4. Mutation + distinct domain error (`BioTooLong`).
    const updateBio = new MutationObserver(queryClient, alice.me.updateBio.mutationOptions());
    const watch = (view: typeof alice) =>
      new QueryObserver(
        queryClient,
        view.me.profile.queryOptions({ staleTime: Infinity }),
      ).subscribe(() => {});
    const stopAlice = watch(alice);
    const stopBob = watch(bob);
    const calls = async () => (await fetch(new URL("/calls", harness.url))).json();
    await calls();
    const before = tokenCalls;
    const requests = vi.spyOn(globalThis, "fetch");
    const updated = await updateBio.mutate("Building with rspc + Clerk");
    expect(requests).toHaveBeenCalledOnce();
    expect(requests.mock.calls[0]?.[1]?.method).toBe("POST");
    requests.mockRestore();
    expect(tokenCalls - before).toBe(1);
    const trace = await calls();
    // Single-flight refresh runs inside `me.updateBio`, so `me.profile` finishes first
    // and `me.updateBio` emits once its single-flight summary is attached.
    expect(trace).toEqual([
      ["me.profile", expect.any(Number), expect.any(Number)],
      ["me.updateBio", expect.any(Number), null],
    ]);
    expect(trace[0][2]).toBe(trace[1][1]);
    stopAlice();
    stopBob();
    expect(updated.bio).toBe("Building with rspc + Clerk");
    const profileState = (view: typeof alice) =>
      queryClient.getQueryState(view.me.profile.queryKey());
    expect(profileState(alice)?.isInvalidated).toBe(false);
    expect(profileState(bob)?.isInvalidated).toBe(false);
    expect(profileState(alice)?.data).toEqual(updated);
    expect(profileState(bob)?.data).toEqual(bobProfile);

    const domain = await rejection(
      updateBio.mutate("x".repeat(200)),
      RspcDomainError<AppError>,
      "bio > 160 chars must fail with domain error",
    );
    expect(domain.error).toEqual({ code: "BioTooLong", detail: { max: 160 } });
    expect(profileState(alice)?.isInvalidated).toBe(false);

    // 5. Composable org layer: missing org -> 403 OrganizationRequired; with org -> 200 OK.
    const missingOrg = await rejection(
      withContext(client, aliceAuth).org.members.query(),
      RspcMiddlewareError<ClerkAuthError>,
      "session without org must fail with 403",
    );
    expect(missingOrg.status).toBe(403);
    expect(missingOrg.error).toEqual({ code: "OrganizationRequired" });

    const members = await as("user_clerk_alice", harness.tokens.aliceOrg).org.members.query();
    expect(members).toEqual({
      org_id: "org_clerk_acme",
      requested_by: "user_clerk_alice",
      role: "org:admin",
      members: ["user_clerk_alice", "teammate@org_clerk_acme"],
    });

    // 6. Security rejections: expired JWT (401), wrong azp (403), forged signature (401), no token (local BadContext).
    for (const [label, token, expectedStatus, expectedCode] of [
      ["expired", harness.tokens.expired, 401, "Expired"],
      ["wrongAzp", harness.tokens.wrongAzp, 403, "UnauthorizedParty"],
      ["wrongSig", harness.tokens.wrongSig, 401, "InvalidToken"],
    ] as const) {
      const rejected = await rejection(
        as(`u_${label}`, token).me.profile.query(),
        RspcMiddlewareError<ClerkAuthError>,
        `${label} must be rejected`,
      );
      expect(rejected.status).toBe(expectedStatus);
      expect(rejected.error.code).toBe(expectedCode);
    }

    const framework = await rejection(
      as("u_null", null).me.profile.query(),
      RspcFrameworkError,
      "a missing token must fail locally",
    );
    expect(framework).toMatchObject({
      code: "BadContext",
      reason: "missing",
      key: "clerkAuth",
      status: undefined,
    });

    // While Clerk loads, queries wait and writes are rejected without being sent.
    const loading = withContext(rspc, {
      clerkAuth: clerkContext({ isLoaded: false, userId: undefined, getToken: async () => null }),
    });
    const waiting = new QueryObserver(queryClient, loading.feed.list.queryOptions());
    const stopWaiting = waiting.subscribe(() => {});
    expect(waiting.getCurrentResult()).toMatchObject({ status: "pending", fetchStatus: "idle" });
    stopWaiting();

    // 7. Key rotation: publish `clerk-key-2` on JWKS server -> verifier automatically refreshes cache on kid miss!
    await fetch(harness.rotateUrl, { method: "POST" });
    const rotatedProfile = await as(
      "user_clerk_alice",
      harness.tokens.aliceRotated,
    ).me.profile.query();
    expect(rotatedProfile.user.session_id).toBe("sess_alice_rot");

    // 8. Authenticated SSE subscription streams items cleanly.
    const notifications: string[] = [];
    await new Promise<void>((resolveSub, rejectSub) => {
      withContext(client, aliceAuth).me.notifications.subscribe(2, {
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

  it("sends a paused write only while the session that issued it is still active", async () => {
    const { rspc } = createClerkRspc(harness.url);
    const signedIn = (userId: string, token: string): ClerkAuthLike => ({
      isLoaded: true,
      userId,
      getToken: async () => token,
    });
    const alice = signedIn("user_clerk_alice", harness.tokens.alice);
    const bob = signedIn("user_clerk_bob", harness.tokens.bob);
    const signedOut: ClerkAuthLike = {
      isLoaded: true,
      userId: null,
      getToken: async () => null,
    };
    let current = alice;
    const queryClient = new QueryClient();
    const requests = vi.spyOn(globalThis, "fetch");
    const pause = async () => {
      current = alice;
      onlineManager.setOnline(false);
      const api = withContext(rspc, { clerkAuth: clerkContext(alice, () => current) });
      const observer = new MutationObserver(queryClient, api.me.updateBio.mutationOptions());
      const write = observer.mutate("written offline").then(
        ({ user }) => user.user_id,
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
    expect(await resumed.write).toBe("user_clerk_alice");
    expect(requests).toHaveBeenCalledOnce();

    // Bob took over the tab. Clerk would now hand out his token.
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
