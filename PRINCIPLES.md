# `rspc` Principles

> **Governance:** Every change to this file must be reviewed and explicitly approved by a human. AI agents and automated tooling must never modify, weaken, or reinterpret these principles without explicit human sign-off.
>
> `PROTOCOL.md` documents the current wire protocol and may evolve freely to serve these principles; this document is the north star.

## 1. An RPC library first and foremost

`rspc` is a **Rust-to-TypeScript RPC library** — typed procedures (queries, mutations, subscriptions, file transfers), transport-neutral execution (HTTP/SSE, Tauri IPC, custom transports), and sound client/cache-freshness contracts.

We strive to be **SOTA / frontier / best-in-class** at everything an RPC layer should do:

- Compile-time Rust ↔ TypeScript contract fidelity and directional serialization safety.
- Typed, hierarchical cache invalidation, causal freshness, 1-RTT single-flight refreshes, and conditional payload reuse.
- Honest write-outcome semantics and clean error classification.
- Bounded streaming, explicit operational limits, and rigorous verification.

## 2. Explicit non-goals

`rspc` intentionally does **not** try to be:

- **A reactive backend or hosted database platform** (e.g. Convex).
- **A client-side normalized store or differential-dataflow sync engine** (e.g. TanStack DB, Zero, ElectricSQL).
- **A full-stack rendering metaframework** — integrate cleanly with Next.js, SolidStart, TanStack Start, Astro, and Tauri instead of duplicating them.
- **Coupled to concrete database drivers** — core `rspc` crates must not depend on `sqlx`, `tokio-postgres`, `diesel`, `sea-orm`, `rusqlite`, `redis`, or similar storage libraries.

## 3. Composable RPC primitives, not application policy

`rspc` does **not** own or police application concerns — such as getting `app ↔ database` transaction consistency right, managing authentication/sessions, or enforcing domain authorization and tenancy models.

Instead, `rspc` provides sharp, **composable RPC primitives** that applications combine to solve those concerns cleanly:

- **Tenant & identity isolation:** `CallContext` declares typed, transport-neutral per-call values; `withContext` is the single canonical way to create immutable scoped client views whose bindings separate stable, public cache identity IDs from per-call value resolution; `freshness_scope(...)` partitions cache revisions and change feeds — while the application owns auth tokens, session lifecycles, and access control.
- **Transactional durability:** `ChangeLog` and `Deps` (`pending_change` / `mark_committed`) let an application persist change events inside its own database transaction — while the application owns its database, transactions, and isolation level.
- **Access revocation:** `deps.evict(...)` gives applications an explicit cache-eviction primitive — while the application decides when access is revoked.
- **Write uncertainty:** `.outcome()` surfaces `acknowledged`, `rejected`, and `unknown` honestly — while the application owns idempotency keys and retry policy.

## 4. Exact fast path when right; self-healing reconciliation when wrong

`rspc` should never act as a database-transaction policeman or fail an already-committed write with a pedantic framework contract error.

- **When the application gets consistency right:** exact tag invalidation, gapless causal revision replay, 1-RTT single-flight refreshes, and zero wasted work.
- **When anything goes wrong** (missed receipts, late middleware tags, sequence gaps, dropped notifications, out-of-order commits, oversized post-commit responses, stale refresh reads): `rspc` degrades gracefully to conservative invalidation or `resync` rather than wedging client caches or failing a committed mutation.

## 5. Pay only for what you use

- A plain query should remain one ordinary `async fn` and one registration. Freshness, single-flight refreshes, live feeds, codecs, and file transfers stay strictly opt-in.
- Prefer one clear canonical way to do each thing, idiomatic Rust ergonomics (e.g. `async fn` in user trait implementations), and lean, modern TypeScript packaging (pure ESM, zero unnecessary runtime dependencies).
