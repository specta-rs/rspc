import { withContext } from "@rspc/client";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useState } from "react";

import { createWorkOsRspc } from "./rspc";
import { dropPausedWrites, useWorkosContext, type WorkOsAuthLike } from "./workos-auth";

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
  // One view for the whole component. Each procedure uses only the keys it declares: while AuthKit
  // loads, or without a session or an organization that a procedure requires, it stays idle.
  const api = withContext(rspc, {
    workosAuth: useWorkosContext(auth),
    organization: auth.isLoading ? undefined : (auth.organizationId ?? null),
  });

  // Drop private data and unsent writes on sign-out so nothing of the previous session is retained.
  useEffect(() => {
    if (!auth.isLoading && !auth.user) {
      queryClient.removeQueries(rspc.me.pathFilter());
      queryClient.removeQueries(rspc.projects.pathFilter());
      dropPausedWrites(queryClient);
    }
  }, [auth.isLoading, auth.user, queryClient]);

  const catalog = useQuery(api.catalog.list.queryOptions());
  const session = useQuery(api.me.session.queryOptions());
  // Cached under `{ workosAuth: [user.id, orgId], organization: orgId }`, so workspaces never share entries.
  const projects = useQuery(api.projects.list.queryOptions());

  // Surfaces RBAC `MissingPermission` cleanly. The filter only covers this workspace.
  const createProject = useMutation(
    api.projects.create.mutationOptions({
      onSuccess: () => {
        void queryClient.invalidateQueries(api.projects.list.pathFilter());
      },
    }),
  );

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
        <button
          type="button"
          onClick={() => createProject.mutate({ name: projectName })}
          disabled={createProject.isPending || !auth.organizationId}
        >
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
