import { type ContextHeaderValue, contextHeader } from "@rspc/client";
import { useMemo } from "react";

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

/**
 * Build a branded `clerkAuth` ContextHeader value.
 *
 * - `id` combines `userId` and active `orgId` so TanStack Query isolates caches across
 *   account and organization switches, while staying stable when Clerk rotates the JWT
 *   every 60 seconds.
 * - `value()` calls `getToken()` fresh on every call, refetch, retry, and page fetch.
 */
export function clerkAuthContext(
  userId: string,
  getToken: ClerkAuthLike["getToken"],
  orgId?: string | null,
): ContextHeaderValue<"clerkAuth"> {
  return contextHeader("clerkAuth", {
    id: orgId ? `${userId}:${orgId}` : userId,
    value: async () => {
      const token = await getToken();
      // Empty string causes `@rspc/client` to reject locally with `ContextHeader`
      // instead of sending a broken `Authorization: Bearer null` header.
      return token ? `Bearer ${token}` : "";
    },
  });
}

/**
 * 3-state adapter for procedures that require Clerk auth (`require_clerk_auth`):
 * - Loading (`!isLoaded`) or signed out (`!userId`) -> `undefined`
 * - Signed in -> `{ clerkAuth }`
 */
export function useClerkRequiredAuth(
  auth: ClerkAuthLike,
): { clerkAuth: ContextHeaderValue<"clerkAuth"> } | undefined {
  const { isLoaded, userId, orgId, getToken } = auth;
  return useMemo(() => {
    if (!isLoaded || !userId) return undefined;
    return { clerkAuth: clerkAuthContext(userId, getToken, orgId) };
  }, [isLoaded, userId, orgId, getToken]);
}

/**
 * 3-state adapter for procedures that accept optional Clerk auth (`optional_clerk_auth`):
 * - Loading (`!isLoaded`) -> `undefined` (avoids flashing anonymous content during hydration)
 * - Signed out (`!userId`) -> `{ clerkAuth: null }`
 * - Signed in -> `{ clerkAuth }`
 */
export function useClerkOptionalAuth(
  auth: ClerkAuthLike,
): { clerkAuth: ContextHeaderValue<"clerkAuth"> | null } | undefined {
  const { isLoaded, userId, orgId, getToken } = auth;
  return useMemo(() => {
    if (!isLoaded) return undefined;
    return {
      clerkAuth: userId ? clerkAuthContext(userId, getToken, orgId) : null,
    };
  }, [isLoaded, userId, orgId, getToken]);
}
