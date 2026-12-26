import { withContext } from "@rspc/client";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useState } from "react";

import { type ClerkAuthLike, dropPausedWrites, useClerkContext } from "./clerk-auth";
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
  // One view for the whole component. Views are cheap and compare by value: no need to memoize.
  // While Clerk loads everything waits. When signed out, procedures with optional auth are called
  // anonymously and those that require a session stay idle.
  const api = withContext(rspc, { clerkAuth: useClerkContext(auth) });

  // Drop private data and unsent writes on sign-out so nothing of the previous user is retained.
  useEffect(() => {
    if (auth.isLoaded && !auth.userId) {
      queryClient.removeQueries(rspc.me.pathFilter());
      queryClient.removeQueries(rspc.org.pathFilter());
      dropPausedWrites(queryClient);
    }
  }, [auth.isLoaded, auth.userId, queryClient]);

  // Optional auth: waits while Clerk loads, caches anonymous vs signed-in independently.
  const feed = useQuery(api.feed.list.queryOptions());

  // Required auth: waits until signed in, caches by `${userId}:${orgId}`.
  const profile = useQuery(api.me.profile.queryOptions());

  // Org-gated query: surfaces `ClerkAuthError::OrganizationRequired` on `error.kind === "middleware"`.
  const orgMembers = useQuery(api.org.members.queryOptions());

  // The server invalidates this viewer's profile after a successful edit.
  const updateBio = useMutation(api.me.updateBio.mutationOptions());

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
          <button
            type="button"
            onClick={() => updateBio.mutate(bioDraft)}
            disabled={updateBio.isPending}
          >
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
