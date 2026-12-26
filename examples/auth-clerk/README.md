# rspc + Clerk (`CallContext` + async middleware)

End-to-end example showing Clerk session JWT authentication with rspc `CallContext`, RS256 JWKS verification, composable organization middleware, `@rspc/client`, and `@rspc/tanstack-query`.

## Architecture

- **Rust `CallContext` (`ClerkSessionToken`)** in `src/auth.rs` names the key (`clerkAuth`) and parses the raw token before `ctx_fn` runs. It knows nothing about HTTP.
- **One `HttpPlan`** (`http_plan` in `src/router.rs`) maps the key to `Authorization: Bearer <jwt>`. The endpoint, the CORS headers and the TypeScript bindings all derive from it. A missing or malformed header is `401 BadContext`.
- **Rust async middleware** (`require_clerk_auth`, `optional_clerk_auth`, `require_clerk_org`) verifies Clerk RS256 session JWTs against Clerk's JWKS endpoint (`/.well-known/jwks.json`) with TTL caching, single-retry key-rotation refresh, `iss` and `azp` checks, and both Clerk v1 (`org_id`) and v2 compact (`o.id`) org claims.
- **TypeScript client (`web/src/clerk-auth.ts`)** has one plain function that turns Clerk's `useAuth()` (`@clerk/clerk-react` or `@clerk/nextjs`) into the value to bind: `undefined` while loading, `null` when signed out, and a provider when signed in. `App.tsx` binds it once with `withContext` and needs no `skipToken`. Query keys embed `${userId}:${orgId}` rather than JWT strings, so 60-second Clerk token refreshes never thrash the TanStack Query cache.
- **Session-bound tokens.** Clerk's `getToken()` answers for whoever is signed in when it runs, and a write paused offline resumes through the provider that issued it. `getFreshToken` therefore returns `null` once the account or organization changed, which rejects the write locally. On sign-out the app also removes private queries and drops paused writes.

## Run with real Clerk

```bash
export CLERK_JWKS_URL="https://<your-clerk-domain>/.well-known/jwks.json"
export CLERK_ISSUER="https://<your-clerk-domain>"
export CLERK_AUTHORIZED_PARTIES="http://localhost:3000"
cargo run -p example-auth-clerk
```

## Run the self-contained E2E suite (no Clerk account required)

The E2E harness spins up a real local RS256 JWKS server (with key rotation) and real `rspc-axum` server, signs real RS256 Clerk JWTs, and runs `@rspc/client` + `@rspc/tanstack-query` against it:

```bash
pnpm --filter @rspc/examples-auth-clerk typecheck
pnpm --filter @rspc/examples-auth-clerk test:e2e
```
