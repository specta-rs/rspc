# rspc + WorkOS AuthKit (`CallContext` + `Layer`)

End-to-end example showing WorkOS AuthKit RS256 access token verification, two `CallContext` keys (session and organization), composable RBAC permission layers, `@rspc/client`, and `@rspc/tanstack-query`.

## Architecture

- **Two Rust `CallContext` types** in `src/auth.rs`:
  - `WorkOsAccessToken` (key `workosAuth`) is sensitive, so the client can only bind a provider.
  - `WorkOsOrg` (key `organization`) is not, so the client binds the plain ID. It isolates workspace caches in TanStack Query.
- **One `HttpPlan`** (`http_plan` in `src/router.rs`) maps them to `Authorization: Bearer <jwt>` and `X-Organization-Id`. The endpoint, the CORS headers and the TypeScript bindings all derive from it. A missing token is `401 BadContext`, a malformed organization `400 BadContext`.
- **Composable Rust `Layer` middleware**:
  - `require_workos_auth()` / `optional_workos_auth()` verify WorkOS AuthKit RS256 JWTs against `https://api.workos.com/sso/jwks/{client_id}` with TTL caching and single-retry key-rotation refresh.
  - `require_permission("projects:write")` checks fine-grained WorkOS RBAC `permissions` claims (`403 MissingPermission`).
  - `require_org_match()` enforces that the organization matches the verified JWT's `org_id` claim (`403 OrganizationMismatch`).
- **TypeScript client (`web/src/workos-auth.ts`)** has one plain function that turns WorkOS AuthKit's `useAuth()` (`@workos-inc/authkit-react`) into the value to bind: `undefined` while loading, `null` when anonymous, and a provider when signed in. `App.tsx` binds it and the organization in one view.
- **Session-bound tokens.** `getAccessToken()` answers for whoever is signed in when it runs, and a write paused offline resumes through the provider that issued it. `getFreshToken` therefore returns `null` once the account or organization changed, which rejects the write locally. On sign-out the app also removes private queries and drops paused writes.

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
