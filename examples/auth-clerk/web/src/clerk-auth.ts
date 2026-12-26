import type { ContextProvider } from "@rspc/client";
import type { QueryClient } from "@tanstack/react-query";
import { useLayoutEffect, useRef } from "react";

/**
 * Structural match for `useAuth()` from `@clerk/clerk-react` and `@clerk/nextjs`.
 * Pass Clerk's `useAuth()` result directly without any extra wrapper.
 */
export interface ClerkAuthLike {
  readonly isLoaded: boolean;
  readonly userId: string | null | undefined;
  readonly orgId?: string | null | undefined;
  readonly getToken: (options?: {
    template?: string;
    skipCache?: boolean;
  }) => Promise<string | null>;
}

/** One cache per account and organization, stable while Clerk rotates the JWT every 60 seconds. */
function sessionId({ isLoaded, userId, orgId }: ClerkAuthLike): string | undefined {
  if (!isLoaded || !userId) return undefined;
  return orgId ? `${userId}:${orgId}` : userId;
}

/**
 * The value to bind as `clerkAuth`. Its three states are Clerk's own:
 * - `undefined` while Clerk loads, so queries wait instead of flashing anonymous content
 * - `null` when signed out
 * - a provider when signed in
 *
 * `latest` returns the current `useAuth()` result whenever a token is needed.
 */
export function clerkContext(
  auth: ClerkAuthLike,
  latest: () => ClerkAuthLike = () => auth,
): ContextProvider | null | undefined {
  if (!auth.isLoaded) return undefined;
  const id = sessionId(auth);
  if (!id) return null;

  // Clerk's `getToken()` answers for whoever is signed in when it runs. A write that was paused
  // offline resumes through this provider, so without the check it could go out as another user.
  // Returning null fails the call locally. Check again after waiting: the session may end meanwhile.
  const getFreshToken = async () => {
    if (sessionId(latest()) !== id) return null;
    const token = await latest().getToken();
    return sessionId(latest()) === id ? token : null;
  };
  return { id, value: getFreshToken };
}

/** `clerkContext` for a component: pass Clerk's `useAuth()` result. */
export function useClerkContext(auth: ClerkAuthLike) {
  const latest = useRef(auth);
  useLayoutEffect(() => {
    latest.current = auth;
  });
  // oxlint-disable-next-line react/refs -- read when a call needs a token, never during render
  return clerkContext(auth, () => latest.current);
}

/**
 * Drop writes that are still waiting for the network. Call this on sign-out: their provider would
 * refuse to send them anyway, and their inputs belong to the session that ended.
 */
export function dropPausedWrites(queryClient: QueryClient) {
  const writes = queryClient.getMutationCache();
  for (const write of writes.findAll({ predicate: ({ state }) => state.isPaused })) {
    writes.remove(write);
  }
}
