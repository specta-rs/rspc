# Posts and authors in one request

Start with `feed` for a screen that can show posts alone. Set `includeAuthors`
to fetch each visible author once. The result has `posts` and an `authors`
list, which is `null` when omitted.

For a screen that always needs an author slot per post, request the named
relationship. The [generated bindings](bindings.ts) give each query its own
result type.

```ts
const feed = await client.feed.query({ limit: 25, includeAuthors: true });
const rows = await client.postsWithAuthors.query(25);
for (const { post, author } of rows) {
  console.log(post.id, author?.name ?? "Unavailable");
}
```

## Run

From the repository root with Rust, Node.js 22+ and pnpm 9 installed, run

```sh
export CARGO_BUILD_JOBS=2
cargo test -p example-dependent-reads
pnpm install --frozen-lockfile --filter @rspc/examples-dependent-reads...
pnpm --filter @rspc/examples-dependent-reads test:e2e
pnpm --filter @rspc/examples-dependent-reads typecheck
```

The [client test](feed.test.ts) starts Axum on a local port. Run
`cargo run -p example-dependent-reads` to regenerate the bindings and
keep the server running at the printed URL.

## Contract

- The [Rust declaration](src/main.rs) fixes the source, the public
  `Post → AuthorId` extractor and the bulk target. Setup asserts both
  function identities are registered. Rust distinguishes `PostId` from
  `AuthorId` even though both export as numbers.
- The server supplies a fixture viewer. Both queries call the same Rust
  functions, which check posts access and authors access separately.
  Only the outer query runs through rspc middleware. Keep required checks
  in the shared functions. Put real session authentication on the router.
- A denied read fails the entire query with `PostsDenied` or `AuthorsDenied`.
  Hidden and missing profiles both produce a `null` slot. Author 3 is hidden.
  The baseline omits unavailable profiles from its list.
- At most 25 posts produce one lookup of at most 24 distinct 32-bit keys
  in first-seen order. Excess rows or keys fail with `PageTooLarge` or
  `TooManyAuthors`. The standalone `authors` query counts duplicates
  toward its limit and preserves their order. The relationship matches
  by ID and repeats profiles in post order, trading bytes for convenience.
- The whole query shares one second and an 8 KiB response limit. The
  lookup runs inline, so dropping the query drops pending work.
- Cache `postsWithAuthors` separately from `posts` and `feed`. If you add
  writes, invalidate both composite queries on post or author changes.
  The example makes imperative calls and seeds no other cache entries.
