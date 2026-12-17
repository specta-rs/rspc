import { skipToken, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useState } from "react";

import { type ClerkAuthLike, useClerkOptionalAuth, useClerkRequiredAuth } from "./clerk-auth";
import { createClerkRspc } from "./rspc";

const { rspc } = createClerkRspc();

/**
 * Example React component wired to Clerk's `useAuth()` (`@clerk/clerk-react` or `@clerk/nextjs`).
 *
 * ```tsx
 * import { useAuth } from "@clerk/clerk-react";
 * export default function Page() {
 *   return <ClerkDashboard auth={useAuth()} />;
 * }
 * ```
 */
export function ClerkDashboard({ auth }: { auth: ClerkAuthLike }) {
  const queryClient = useQueryClient();
  const [bioDraft, setBioDraft] = useState("");
  const requiredContext = useClerkRequiredAuth(auth);
  const optionalContext = useClerkOptionalAuth(auth);

  // Evict private cached queries on sign-out so previous user data is not retained in memory.
  useEffect(() => {
    if (auth.isLoaded && !auth.userId) {
      queryClient.removeQueries(rspc.me.pathFilter());
      queryClient.removeQueries(rspc.org.pathFilter());
    }
  }, [auth.isLoaded, auth.userId, queryClient]);

  // Optional auth: waits while Clerk loads, caches anonymous vs signed-in independently.
  const feed = useQuery(
    rspc.feed.list.queryOptions(optionalContext ? { context: optionalContext } : skipToken),
  );

  // Required auth: skips until signed in, caches by `${userId}:${orgId}`.
  const profile = useQuery(
    rspc.me.profile.queryOptions(requiredContext ? { context: requiredContext } : skipToken),
  );

  // Org-gated query: surfaces `ClerkAuthError::OrganizationRequired` on `error.kind === "middleware"`.
  const orgMembers = useQuery(
    rspc.org.members.queryOptions(requiredContext ? { context: requiredContext } : skipToken),
  );

  // Mutations take `{ input, context }` at call time so clicking never captures a stale user.
  // The server invalidates this viewer's profile after a successful edit.
  const updateBio = useMutation(rspc.me.updateBio.mutationOptions());

  const onSaveBio = () => {
    if (!requiredContext) return;
    updateBio.mutate({ input: bioDraft, context: requiredContext });
  };

  return (
    <main>
      <h1>rspc + Clerk</h1>

      <section>
        <h2>Feed</h2>
        <ul>
          {feed.data?.items.map((item) => (
            <li key={item}>{item}</li>
          ))}
        </ul>
      </section>

      {profile.error?.kind === "middleware" && (
        <p role="alert">
          Auth error ({profile.error.status}): {profile.error.error.code}
        </p>
      )}

      {profile.data && (
        <section>
          <h2>Profile ({profile.data.user.user_id})</h2>
          <p>Bio: {profile.data.bio}</p>
          <input
            value={bioDraft}
            onChange={(e) => setBioDraft(e.target.value)}
            placeholder="Update bio"
          />
          <button type="button" onClick={onSaveBio} disabled={updateBio.isPending}>
            Save
          </button>
          {updateBio.error?.kind === "domain" && (
            <p>Bio too long (max {updateBio.error.error.detail.max} characters).</p>
          )}
        </section>
      )}

      {orgMembers.error?.kind === "middleware" &&
        orgMembers.error.error.code === "OrganizationRequired" && (
          <p>Select an active Clerk Organization to view team members.</p>
        )}

      {orgMembers.data && (
        <section>
          <h2>Organization {orgMembers.data.org_id}</h2>
          <p>Members: {orgMembers.data.members.join(", ")}</p>
        </section>
      )}
    </main>
  );
}
