# Call context

Typed values that a caller attaches to a call besides its input: a session token,
the active organization, an upload key. Middleware declares them with
[`CallContext`](../crates/procedure/src/context.rs), an
[`HttpPlan`](../crates/http/src/plan.rs) maps them to HTTP, and
[`withContext`](../packages/client/README.md#call-context) binds them once per identity.

## Limits

Check these first when a call fails with `BadContext`. They hold on every transport
and are enforced before middleware, admission and your context function run.

| What                 | Limit                                                                                                        | Reason in `BadContext`   |
| -------------------- | ------------------------------------------------------------------------------------------------------------ | ------------------------ |
| Key                  | 1-64 ASCII chars: starts `a-z`, ends alphanumeric, interior `-`, `_`, `.` (non-consecutive), not JS-reserved | Router or plan fails     |
| One value            | 1 to 16,384 bytes                                                                                            | `too_large` or `missing` |
| Characters           | Printable ASCII without surrounding spaces. Encode anything else, for example with Base64                    | `invalid`                |
| All values of a call | 64 entries and 64 KiB of keys and values                                                                     | `too_large`              |
| Declarations         | One Rust type and one sensitivity per key in a router and its file routes                                    | Router or plan fails     |
| HTTP header names    | Lowercase tokens, one key each. Not `cookie`, `x-rspc-*`, `sec-*` and other reserved headers                 | Plan fails               |

Your proxy may be stricter. Many cap all request headers at 8 KiB, so a 16 KiB token
passes rspc and still fails in front of it with a bare 400 or 431, which clients report as
a `transport` error.

- **An empty value is missing.** A provider that returns `""`, `null` or `undefined`
  rejects the call. It never turns the call anonymous. Bind `null` for that.
- **`Bearer ` belongs to the plan.** Providers return the raw token. A value that
  already has the prefix is `invalid`.
- **IDs are public.** They go into cache keys and devtools. Values never do.
- **Parsing cannot verify.** `parse` runs before middleware and picks no status. Check
  signatures in middleware, where a typed error can say what is wrong.

## Forgetting to bind a key

A procedure whose context is not bound cannot be called. The compiler says what to do:

```text
... is not assignable to method's 'this' of type
'"Bind this first: withContext(view, { session: ... })"'.
```

The bindings of a view are part of its type, for routers of any size. CI checks a router of
100 procedures against a [fixed budget](../scripts/ts-stress.mjs) of compiler work.

## Keys that only a file route uses

Uploads and downloads declare context like procedures do. Include their entries in the
one plan of the deployment:

```rust
let plan = HttpContext::new()
    .bearer::<SessionToken>()
    .api_key::<UploadKey>("x-upload-key")
    .include_entries(&files.context_entries()) // or `.include_context::<UploadKey>()`
    .include_uploads(true)
    .compile(router.compile()?)?;
plan.export_typescript_to(&Typescript::default(), "bindings.ts")?;
```

The generated `Procedures` type and `rpc.context` then name `uploadKey` too, so
`withContext(api, { uploadKey: { id, value } })` binds it with the same checks as any
other key. A request header that collides with it is rejected on every call.

## Two hashes

| Generated value | Covers                                                                                                                                  | Use it to                            |
| --------------- | --------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------ |
| `contractHash`  | Operations, wire types, and which context keys are required and sensitive                                                               | Compare routers, over any transport  |
| `httpPlanHash`  | The methods and context keys of each procedure, the header, scheme and sensitivity of each key, and which keys only file routes declare | Compare a client build with a server |

Moving a token from `Authorization` to `x-session` breaks deployed HTTP clients and no
Tauri client. It changes only `httpPlanHash`. Read both from `clientRuntime(client)`, and
the latter from `plan.contract().http_plan_hash()` in Rust. rspc does not enforce a match:
serve the value from your own version endpoint if you want to prompt for a reload.
