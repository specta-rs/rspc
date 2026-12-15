# rspc + Clerk (`ContextHeader` + async middleware)

End-to-end example showing Clerk session JWT authentication with rspc `ContextHeader`, RS256 JWKS verification, composable organization middleware, `@rspc/client`, and `@rspc/tanstack-query`.

## Architecture

- **Rust `ContextHeader` (`ClerkSessionToken`)** in `src/auth.rs` extracts `Authorization: Bearer <jwt>` before `ctx_fn` runs (`401 ContextHeader` on missing or malformed headers, `Cache-Control: private, no-store`, and `Vary: authorization` on `GET`).
- **Rust async middleware** (`require_clerk_auth`, `optional_clerk_auth`, `require_clerk_org`) verifies Clerk RS256 session JWTs against Clerk's JWKS endpoint (`/.well-known/jwks.json`) with TTL caching, single-retry key-rotation refresh, `iss` and `azp` checks, and both Clerk v1 (`org_id`) and v2 compact (`o.id`) org claims.
- **TypeScript client (`web/src/clerk-auth.ts`)** wraps Clerk's `useAuth()` (`@clerk/clerk-react` or `@clerk/nextjs`) into 3-state helpers (`undefined` while loading, `{ clerkAuth: null }` when anonymous, `{ clerkAuth }` when signed in). Query keys embed `${userId}:${orgId}` rather than JWT strings so 60-second Clerk token refreshes never thrash the TanStack Query cache.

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
