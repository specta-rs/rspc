import { skipToken, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useState } from "react";

import { createWorkOsRspc } from "./rspc";
import {
  useWorkOsOptionalAuth,
  useWorkOsOrgContext,
  useWorkOsRequiredAuth,
  type WorkOsAuthLike,
} from "./workos-auth";

const { rspc } = createWorkOsRspc();

/**
 * Example React component wired to WorkOS AuthKit's `useAuth()` (`@workos-inc/authkit-react`).
 *
 * ```tsx
 * import { useAuth } from "@workos-inc/authkit-react";
 * export default function Page() {
 *   return <WorkOsWorkspace auth={useAuth()} />;
 * }
 * ```
 */
export function WorkOsWorkspace({ auth }: { auth: WorkOsAuthLike }) {
  const queryClient = useQueryClient();
  const [projectName, setProjectName] = useState("");
  const optionalContext = useWorkOsOptionalAuth(auth);
  const sessionContext = useWorkOsRequiredAuth(auth);
  const orgContext = useWorkOsOrgContext(auth);

  // Evict private cached queries on sign-out so previous session/org data is not retained.
  useEffect(() => {
    if (!auth.isLoading && !auth.user) {
      queryClient.removeQueries(rspc.me.pathFilter());
      queryClient.removeQueries(rspc.projects.pathFilter());
    }
  }, [auth.isLoading, auth.user, queryClient]);

  const catalog = useQuery(
    rspc.catalog.list.queryOptions(optionalContext ? { context: optionalContext } : skipToken),
  );
  const session = useQuery(
    rspc.me.session.queryOptions(sessionContext ? { context: sessionContext } : skipToken),
  );
  // Cached under `{ workosAuth: [user.id, orgId], organization: orgId }` — switching workspaces isolates cache automatically!
  const projects = useQuery(
    rspc.projects.list.queryOptions(orgContext ? { context: orgContext } : skipToken),
  );

  // Mutation takes `{ input, context }` at call time and surfaces RBAC `MissingPermission` cleanly.
  const createProject = useMutation(
    rspc.projects.create.mutationOptions({
      onSuccess: () => {
        void queryClient.invalidateQueries(rspc.projects.list.pathFilter());
      },
    }),
  );

  const onCreate = () => {
    if (!orgContext) return;
    createProject.mutate({
      input: { name: projectName },
      context: orgContext,
    });
  };

  return (
    <main>
      <h1>rspc + WorkOS AuthKit</h1>
      <p>Catalog tier: {catalog.data?.tier ?? "loading"}</p>

      {session.data && (
        <section>
          <h2>Session</h2>
          <p>
            User: {session.data.user_id} (role: {session.data.role ?? "none"})
          </p>
        </section>
      )}

      <section>
        <h2>Projects</h2>
        <ul>
          {projects.data?.map((project) => (
            <li key={project.id}>{project.name}</li>
          ))}
        </ul>
        <input
          value={projectName}
          onChange={(e) => setProjectName(e.target.value)}
          placeholder="New project name"
        />
        <button type="button" onClick={onCreate} disabled={createProject.isPending || !orgContext}>
          Create project
        </button>

        {createProject.error?.kind === "middleware" &&
          createProject.error.error.code === "MissingPermission" && (
            <p role="alert">
              Missing required permission: {createProject.error.error.detail.permission}
            </p>
          )}

        {createProject.error?.kind === "domain" && (
          <p role="alert">Project name cannot be empty.</p>
        )}
      </section>
    </main>
  );
}
