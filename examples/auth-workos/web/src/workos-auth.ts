import { type ContextHeaderValue, contextHeader } from "@rspc/client";
import { useMemo } from "react";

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
 * Build a branded `workosAuth` ContextHeader value backed by WorkOS AuthKit's `getAccessToken()`.
 *
 * `id` includes both `userId` and active `organizationId` so org-scoped session roles and
 * permissions isolate cleanly in TanStack Query, while staying stable across access token
 * refreshes. `value()` fetches a fresh JWT on every call, retry, refetch, and page fetch.
 */
export function workosAuthContext(
  userId: string,
  getAccessToken: WorkOsAuthLike["getAccessToken"],
  organizationId?: string | null,
): ContextHeaderValue<"workosAuth"> {
  return contextHeader("workosAuth", {
    id: JSON.stringify([userId, organizationId ?? null]),
    value: async () => {
      const token = await getAccessToken();
      return token ? `Bearer ${token}` : "";
    },
  });
}

/** Static shorthand for the non-secret `x-organization-id` ContextHeader. */
export function workosOrgContext(organizationId: string): ContextHeaderValue<"organization"> {
  return contextHeader("organization", organizationId);
}

/**
 * 3-state adapter for procedures requiring WorkOS AuthKit authentication only (`me.session`).
 */
export function useWorkOsRequiredAuth(
  auth: WorkOsAuthLike,
): { workosAuth: ContextHeaderValue<"workosAuth"> } | undefined {
  const { isLoading, user, organizationId, getAccessToken } = auth;
  return useMemo(() => {
    if (isLoading || !user) return undefined;
    return {
      workosAuth: workosAuthContext(user.id, getAccessToken, organizationId),
    };
  }, [isLoading, user, organizationId, getAccessToken]);
}

/**
 * 3-state adapter for procedures requiring BOTH WorkOS auth and an active Organization
 * (`projects.list`, `projects.create`, `projects.events`).
 */
export function useWorkOsOrgContext(auth: WorkOsAuthLike):
  | {
      workosAuth: ContextHeaderValue<"workosAuth">;
      organization: ContextHeaderValue<"organization">;
    }
  | undefined {
  const { isLoading, user, organizationId, getAccessToken } = auth;
  return useMemo(() => {
    if (isLoading || !user || !organizationId) return undefined;
    return {
      workosAuth: workosAuthContext(user.id, getAccessToken, organizationId),
      organization: workosOrgContext(organizationId),
    };
  }, [isLoading, user, organizationId, getAccessToken]);
}

/**
 * 3-state adapter for procedures accepting optional WorkOS authentication (`catalog.list`).
 */
export function useWorkOsOptionalAuth(
  auth: WorkOsAuthLike,
): { workosAuth: ContextHeaderValue<"workosAuth"> | null } | undefined {
  const { isLoading, user, organizationId, getAccessToken } = auth;
  return useMemo(() => {
    if (isLoading) return undefined;
    return {
      workosAuth: user ? workosAuthContext(user.id, getAccessToken, organizationId) : null,
    };
  }, [isLoading, user, organizationId, getAccessToken]);
}
