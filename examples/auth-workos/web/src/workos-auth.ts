import type { ContextProvider } from "@rspc/client";
import type { QueryClient } from "@tanstack/react-query";
import { useLayoutEffect, useRef } from "react";

/**
 * Structural match for `useAuth()` from `@workos-inc/authkit-react`.
 * Pass WorkOS AuthKit's `useAuth()` result directly without any extra wrapper.
 */
export interface WorkOsAuthLike {
  readonly isLoading: boolean;
  readonly user: { readonly id: string; readonly email?: string } | null;
  readonly organizationId?: string | null | undefined;
  readonly getAccessToken: () => Promise<string>;
}

/**
 * Includes the active organization because the token's role and permissions depend on it. Stays
 * stable across access token refreshes.
 */
function sessionId({ isLoading, user, organizationId }: WorkOsAuthLike): string | undefined {
  if (isLoading || !user) return undefined;
  return JSON.stringify([user.id, organizationId ?? null]);
}

/**
 * The value to bind as `workosAuth`: `undefined` while AuthKit loads, `null` when signed out, and
 * a provider when signed in. `latest` returns the current `useAuth()` result whenever a token is
 * needed.
 */
export function workosContext(
  auth: WorkOsAuthLike,
  latest: () => WorkOsAuthLike = () => auth,
): ContextProvider | null | undefined {
  if (auth.isLoading) return undefined;
  const id = sessionId(auth);
  if (!id) return null;

  // `getAccessToken()` answers for whichever user and organization are active when it runs. A write
  // that was paused offline resumes through this provider, so without the check it could go out as
  // another user. Returning null fails the call locally. Check again after waiting: the session may
  // end meanwhile.
  const getFreshToken = async () => {
    if (sessionId(latest()) !== id) return null;
    const token = await latest().getAccessToken();
    return sessionId(latest()) === id ? token : null;
  };
  return { id, value: getFreshToken };
}

/** `workosContext` for a component: pass AuthKit's `useAuth()` result. */
export function useWorkosContext(auth: WorkOsAuthLike) {
  const latest = useRef(auth);
  useLayoutEffect(() => {
    latest.current = auth;
  });
  // oxlint-disable-next-line react/refs -- read when a call needs a token, never during render
  return workosContext(auth, () => latest.current);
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
