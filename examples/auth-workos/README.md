# rspc + WorkOS AuthKit (`ContextHeader` + `Layer`)

End-to-end example showing WorkOS AuthKit RS256 access token verification, multi-key `ContextHeader` (`Authorization` + `X-Organization-Id`), composable RBAC permission layers, `@rspc/client`, and `@rspc/tanstack-query`.

## Architecture

- **Multi-key Rust `ContextHeader`** in `src/auth.rs`:
  - `WorkOsAccessToken` (`KEY = "workosAuth"`, `HEADER = "authorization"`) extracts `Bearer <jwt>` before `ctx_fn` runs.
  - `WorkOsOrgHeader` (`KEY = "organization"`, `HEADER = "x-organization-id"`) validates `org_*` format before `ctx_fn` runs and isolates workspace caches in TanStack Query.
- **Composable Rust `Layer` middleware**:
  - `require_workos_auth()` / `optional_workos_auth()` verify WorkOS AuthKit RS256 JWTs against `https://api.workos.com/sso/jwks/{client_id}` with TTL caching and single-retry key-rotation refresh.
  - `require_permission("projects:write")` checks fine-grained WorkOS RBAC `permissions` claims (`403 MissingPermission`).
  - `require_org_match()` enforces that `x-organization-id` matches the verified JWT's `org_id` claim (`403 OrganizationMismatch`).
- **TypeScript client (`web/src/workos-auth.ts`)** wraps WorkOS AuthKit's `useAuth()` (`@workos-inc/authkit-react`) into 3-state helpers (`undefined` while loading, `{ workosAuth: null }` when anonymous, `{ workosAuth, organization }` when signed into an organization).

## Run with real WorkOS AuthKit

```bash
export WORKOS_CLIENT_ID="client_01..."
cargo run -p example-auth-workos
```

## Run the self-contained E2E suite (no WorkOS account required)

The E2E harness spins up a real local RS256 JWKS server (with key rotation) and real `rspc-axum` server, signs real RS256 WorkOS AuthKit JWTs, and runs `@rspc/client` + `@rspc/tanstack-query` against it:

```bash
pnpm --filter @rspc/examples-auth-workos typecheck
pnpm --filter @rspc/examples-auth-workos test:e2e
```
