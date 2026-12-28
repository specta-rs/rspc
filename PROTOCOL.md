# rspc protocol, version 3

The [sans-I/O core](crates/protocol) defines a single call model shared across
HTTP/SSE, Tauri IPC, and Rust's in-process test caller. HTTP has no wire
version negotiation; Tauri IPC tags requests with `"method":"requestV3"` and
requires matching plugin and client versions. Clients MUST NOT retry a mutation
to probe server capabilities.

The keywords `MUST`, `MUST NOT`, `SHOULD`, and `MAY` have the meanings defined
in RFC 2119. Each rule has a stable identifier.

## Shared contract

- **CORE-01** Each call selects one procedure and one input. Drivers resolve
  the procedure kind from the router. If a caller supplies a kind, the driver
  MUST verify it before execution. Declared admission limits MUST be enforced
  before building context. The driver owns timers, cancellation, supervision,
  and I/O.
- **CORE-02** All profiles use the outcomes in ENV-01 and the unary cardinality
  rule in RES-02. A mutation emits `change` metadata only after its producer
  completes with `ok` (or after a transactional commit; see FRESH-03). A failed
  or skipped optional refresh MUST preserve the original write outcome and its
  metadata.
  For a single successful unary value, the server serializes the value while
  it is available and finalizes freshness after the producer reaches EOF.
  This includes dependencies recorded synchronously by finish observers and
  held guards during that final poll, even if the data exceeds LIM-02.
- **CORE-03** Once started, a subscription emits zero or more `ok` items and at
  most one terminal outcome. Normal exhaustion emits `done`. The first error or
  failure terminates the stream; the server MUST NOT emit `done` after it.
  Cancellation MAY stop delivery before a terminal outcome. The driver MUST
  drop the producer on termination or cancellation, subject to CANCEL-01. A
  resumable subscription (Section 6.1) MAY attach a validated opaque event ID to
  any `ok` item; untracked items and terminal outcomes MUST NOT carry an event
  ID.
- **CORE-04** Envelope size (LIM-02) is measured as the UTF-8 byte length of
  the serialized JSON envelope—including `refreshed`, `fresh`, and `unchanged`—
  before adding transport framing, and applies to every emitted value and typed
  error. Mutation `change` metadata is independently bounded via tag collapsing
  (FRESH-03) and exempt from LIM-02 so committed invalidation receipts are never
  lost when a response hits the byte limit. Resumable subscription event IDs are
  independently bounded to 1–1,024 ASCII bytes (RESUME-02) and exempt from
  LIM-02. A catchable application panic, serialization failure, invalid emitted
  event ID, or event ID emitted on a non-resumable or unary call produces a
  fixed `Internal` envelope (without an event ID); diagnostics remain local. A
  panic while dropping a producer MUST NOT replace an already-decided result.
- **CORE-05** Across all profiles, context-only middleware runs before typed
  input decoding. A layer that rejects a call without continuing MUST prevent
  the procedure's input deserializer, change-log head read, and resolver from
  running. A layer that accepts typed input runs after decoding. On a
  versioned query the server MUST capture the pre-read watermark after
  context middleware succeeds and before calling any typed layer or resolver.

### Tauri IPC

- **IPC-01** Clients invoke `plugin:rspc|handle_rpc` with a fresh channel and
  `req` shaped like `{"method":"requestV3","params":{"path":"users.get","kind":"query","input":7}}`.
  Call context (Section 8) travels in the optional JSON object
  `params.context`, which maps keys to raw string values, such as
  `"context":{"clerkAuth":"eyJ..."}`. Clients omit it when no value is sent and
  MUST reject a non-string value locally before serializing. The plugin MUST
  tell an omitted `context` from a malformed one: `null`, any other non-object,
  a non-string value and an undeclared key fail with `BadContext` (CTX-04).
  A resumable subscription MAY additionally include an optional string
  `"lastEventId"` inside `params`. Unknown request methods MUST be rejected
  before dispatch. A mismatched kind MUST fail with `BadInput`. Before call
  context checks, admission, and context construction, an explicit `null`,
  non-string, invalid (RESUME-02), or disallowed `lastEventId` (on a query,
  mutation, or non-resumable subscription) MUST fail with `BadInput`.
  Clients MUST reject per-call HTTP headers and method overrides locally, and
  MUST reject invalid `lastEventId` locally with `BadInput`. A mutation MAY
  carry `refresh`, `maxReads` and `timeoutMs` inside `params`, with the shapes,
  limits and effects of SFM-01 to SFM-05. Its inline reads authorize against
  the same `params.context`. Malformed or misplaced offers fail with `BadInput`.
- **IPC-02** The command returns `{"type":"started"}` or
  `{"type":"failed","frame":...}`. A failed start sends no channel messages.
  Each channel frame has the shape
  `{"envelope":{"type":"ok","data":7}}`, with an optional top-level `"eventId":"..."` on tracked `ok` frames of a resumable subscription
  (omitted on untracked items, terminal frames, and unary responses). Frames
  carry no HTTP status, so client errors received over IPC have no `status`.
  Clients MUST buffer
  subscription frames arriving before the start acknowledgement (default cap:
  1,024 frames). On buffer overflow, the client reports a local `transport`
  error and sends one abort once registration succeeds. Typed input decoding
  errors after registration are delivered as a single terminal `BadInput`
  channel frame.
- **IPC-03** To cancel a call, clients send
  `{"method":"abort","params":<channel id>}`, which is acknowledged with
  `{"type":"aborted"}`. Channel IDs are scoped to the window; destroying a
  window cancels its remaining calls. Supervised mutations MAY finish without
  delivering results.
- **IPC-04** Subscriptions are flow controlled, because a channel has no
  backpressure of its own. The start request MAY carry `window`, the number of
  items the client takes before it acknowledges any (1 to 1,024, clamped;
  default 256). Each `ok` frame uses one credit. A terminal frame uses none, so
  a client that has stopped reading still learns that the stream is over. At
  zero credit the plugin may hold at most one buffered `ok` item (polled to
  detect completion) before pausing further polling until credit arrives; it
  MUST NOT deliver more than `window` unacknowledged `ok` frames. The client
  returns credit for items its consumer has taken with
  `{"method":"ack","params":{"channel":<channel id>,"frames":<count>}}`, which is
  answered with `{"type":"acked"}`. Credit MUST NOT exceed the window. An
  acknowledgement for an unknown channel has no effect.

### In-process calls

The in-process test profile (`TestCaller`) passes the server context directly
and call context by key (`with_context::<C>(raw)`), without HTTP framing or
network I/O. It decodes output values and domain errors into Rust types, surfaces middleware errors
separately, enforces declared limits and `Last-Event-ID` validation (RESUME-02,
RESUME-03), and retains local diagnostics for assertions. Dropping a unary call
future drops the call; detached supervision and inline single-flight refreshes
do not run.

Subscriptions validate procedure registration, the resume position (via
`.last_event_id(...)`), and call context on creation.
The first poll runs context middleware, decodes typed input only if middleware
continues, and runs setup. Setup errors, including `BadInput`, terminate the
call. Polling drives the stream on demand, yielding `Some(Ok(item))` (decodable
as either `Tracked<T>` or plain `T`), at most one terminal `Some(Err(error))`,
and fused `None` thereafter. Dropping a pending read leaves the subscription
open; dropping the subscription handle cancels the producer.

## HTTP and SSE

The remaining sections specify the HTTP profile. There is no HTTP version
negotiation. HTTP routing, status codes, header handling, SSE framing,
keepalives, and graceful shutdown apply to this profile only.

## 1. Terms

These terms have fixed meanings throughout this document:

- **Prefix**: the URL path where the server mounts the transport, for example
  `/rspc`.
- **Key**: the dot-joined name of a procedure, for example `users.get`.
- **Kind**: `query`, `mutation`, or `subscription`, determined by the router.
- **Item**: one output value or one error produced by a procedure.
- **Envelope**: one of the JSON objects defined in Section 4.
- **Application code**: the context function, middleware, resolvers, and their
  input/output serialization logic.
- **Call context**: typed values a caller attaches to a call, declared by a
  procedure's middleware chain and named by a key. Each transport decides how
  they travel. Not to be confused with the server context built by the context
  function.
- **Drop** (verb): stop a procedure, stop polling its future or stream, and run
  its destructors.

## 2. Routing and methods

- **HTTP-01** The server maps a procedure with key `K` to `{prefix}/{K}`. It
  extracts the single path segment after the prefix, percent-decodes it, and
  compares the decoded bytes case-sensitively against each registered procedure
  key. Procedure keys MUST NOT contain `/`.
- **HTTP-02** For every other path under the prefix, the server sends status
  `404` with code `NotFound` for any HTTP method. Other paths include unknown
  keys, an empty segment, extra segments, and a trailing `/`.
- **HTTP-03** Permitted HTTP methods depend only on the procedure kind:

  | Kind           | Permitted methods | `Allow` header value |
  | -------------- | ----------------- | -------------------- |
  | `query`        | `GET`, `POST`     | `GET, POST`          |
  | `mutation`     | `POST`            | `POST`               |
  | `subscription` | `GET`, `POST`     | `GET, POST`          |

- **HTTP-04** For any other HTTP method on a registered procedure, the server
  sends status `405` with code `MethodNotAllowed` and the `Allow` header from
  HTTP-03. This includes `HEAD`, `OPTIONS`, `PUT`, `PATCH`, `DELETE`, and `GET`
  on a mutation.
- **HTTP-05** For a `HEAD` request, the server sends the applicable status and
  headers (HTTP-02, HTTP-04, or LIM-04) with an empty body.
- **HTTP-06** The server ignores the `Accept` header. The response format
  depends only on the procedure kind and outcome (RES-01, RES-03, SSE-01).

## 3. Input

- **IN-01** Each procedure accepts one JSON value as input. If input is absent,
  the server uses `null`.
- **IN-02** On `GET`, the server reads input from the `input` query parameter,
  decoded as `application/x-www-form-urlencoded` with strict percent-decoding
  and UTF-8 validation. Malformed `%` escapes or invalid UTF-8 produce
  `400 BadInput`. A missing or empty `input` parameter decodes as `null`. More
  than one `input` parameter produces `400 BadInput`. Other query parameters
  are ignored, and the request body is not read.
- **IN-03** On `POST`, the request MUST include a `Content-Type` header whose
  media type is `application/json` (case-insensitive). Parameters after `;`
  (such as `; charset=utf-8`) are ignored. Otherwise the server sends status
  `415` with code `UnsupportedMediaType`, even when the body is empty. This
  check acts as a CSRF guard because HTML forms cannot send `application/json`
  and cross-origin `fetch` triggers a CORS preflight.
- **IN-04** On `POST`, the body MUST be a JSON object with exactly one `input`
  field (including `{"input":null}` for unit input). A mutation MAY also
  include one `refresh` array with optional sibling fields `maxReads` and
  `timeoutMs` (SFM-01). Empty bodies, duplicate or unknown top-level fields,
  and all other JSON shapes MUST produce `400 BadInput` before application code
  runs. The server MUST preserve the raw JSON of `input` for typed
  deserialization and ignore the query string.
- **IN-05** The default body limit is 2 MiB (2,097,152 bytes; configurable). A
  body exceeding the limit produces status `413` with code `PayloadTooLarge`.
  If `Content-Length` exceeds the limit, the server MUST reject the request
  without reading the body. The server MUST NOT buffer more bytes than the
  limit. For every mutation, the initial read cap includes the separate SFM-01
  allowance even when SFM is disabled, and the base body limit is re-checked
  after decoding the envelope.
- **IN-06** Non-empty input MUST be valid UTF-8 containing a single JSON value
  (RFC 8259) with optional surrounding whitespace. Anything else—including
  whitespace-only input or body read errors such as malformed chunk framing or
  truncated bodies—produces `400 BadInput`. The underlying HTTP layer MAY
  reject malformed HTTP framing before routing (for example non-numeric
  `Content-Length` or non-UTF-8 URI bytes) with a plain `400` response and no
  envelope.
- **IN-07** Only after context middleware continues the call (CORE-05) may
  the server deserialize the JSON value into the procedure's input type.
  A typed deserialization failure produces `400 BadInput` before any response
  bytes are sent. `BadInput` MUST NOT occur inside an SSE stream.

## 4. Envelope

- **ENV-01** Each JSON response body and each procedure SSE `data` payload is
  one envelope:

  | `type`             | Shape                                         | Meaning                                    |
  | ------------------ | --------------------------------------------- | ------------------------------------------ |
  | `ok`               | `{"type":"ok","data":<T>}`                    | One output value from the procedure.       |
  | `error`            | `{"type":"error","error":<E>}`                | One typed error from the procedure.        |
  | `middleware_error` | `{"type":"middleware_error","error":<M>}`     | One typed error from a middleware layer.   |
  | `failure`          | `{"type":"failure","code":<C>,"message":<S>}` | The framework could not complete the call. |
  | `done`             | `{"type":"done"}`                             | The stream ended normally.                 |

- **ENV-02** The server sends only the keys shown in ENV-01 plus the `reason`
  and `key` fields of a `BadContext` failure (CTX-04) and the optional
  `ok`-envelope fields `refreshed` (SFM-04), `fresh` (FRESH-01), `unchanged`
  (FRESH-02), and `change` (FRESH-03). On `ok`, `data` MUST be present (even
  when `null`) unless `unchanged` is `true` (FRESH-02). On `error` and
  `middleware_error`, `error` MUST be present (even when `null`).
- **ENV-03** `<E>` is the serialized domain error of the procedure; `<M>` is
  the serialized error of a middleware layer. The server MUST NOT synthesize an
  `error` or `middleware_error` envelope on its own.
- **ENV-04** The `code` field of a `failure` envelope uses these values:

  | `code`                 | HTTP status | `message`                               |
  | ---------------------- | ----------- | --------------------------------------- |
  | `NotFound`             | `404`       | `procedure not found`                   |
  | `MethodNotAllowed`     | `405`       | `method not allowed`                    |
  | `UnsupportedMediaType` | `415`       | `content-type must be application/json` |
  | `PayloadTooLarge`      | `413`       | `request body too large`                |
  | `BadInput`             | `400`       | varies (ENV-05)                         |
  | `BadContext`           | `400`/`401` | varies (CTX-04)                         |
  | `Forbidden`            | `403`       | `request forbidden` (file transfers)    |
  | `Internal`             | `500`       | `internal server error`                 |
  | `Timeout`              | `504`       | `procedure timed out`                   |
  | `Unavailable`          | `503`       | `service unavailable`                   |

- **ENV-05** The `BadInput` message is human-readable diagnostic text derived
  only from request input framing, `Last-Event-ID` validation (never echoing the
  raw header value), and deserializer errors. Its exact text is not part of the
  wire contract.
- **ENV-06** `Internal` applies to these failures:
  - A context build failure.
  - A panic in application code or a call context parser.
  - A middleware error with status `>= 500`.
  - A failure to serialize a value, domain error, or middleware error.
  - A serialized response or SSE frame exceeding the response limit (LIM-02).
  - An invalid emitted event ID (RESUME-02) or an event ID emitted by a
    non-resumable or unary procedure (RESUME-04).
  - A violation of unary cardinality (RES-02).
  - Any other failure that is not a domain error, middleware error,
    `BadContext`, or `BadInput`.

  Its `message` is always the constant in ENV-04. Panic payloads, error
  sources, type names, and backtraces MUST NOT appear in any response; the
  server SHOULD log them locally.

- **ENV-07** The `message` field is for humans only. Clients MUST NOT branch on
  `message` text. `BadContext` envelopes additionally carry `reason` and, for a
  declared key, `key` (CTX-04), so that a client can tell "sign in" from "pick a
  workspace".

## 5. Query and mutation responses

- **RES-01** For a query or mutation, the server sends one JSON response with
  `Content-Type: application/json`, default `Cache-Control: no-store` (or
  `Cache-Control: private, no-store` per RES-04, CTX-05, RESUME-03, SFM-04,
  FRESH-02, or scoped FRESH-01, unless an eligible `GET` query opts into HTTP
  caching per RES-04), and one envelope in the body. The HTTP status is `200`
  for `ok` (or `304 Not Modified` with an empty body on a cacheable `GET` query
  matching `If-None-Match` per RES-04), `422` for `error`, `400`–`499` (default
  `422`) for `middleware_error`, and the ENV-04 status for `failure`. The server
  MUST finish serializing the full body before sending the status.
- **RES-02** A query or mutation produces a single result, not a stream:
  - If the first item is a domain error or middleware error, the server sends
    the error response immediately and drops the procedure.
  - If the first item is a value, the server polls the producer once more. If
    it ends, the server sends `200`. If it yields a second item of any kind,
    the server drops the procedure and sends `500 Internal`.
  - If the producer ends with no items, the server sends `500 Internal`.
- **RES-03** Failures in ORD-01 steps 1 to 10 and subscription setup failures
  (SSE-01) use the RES-01 JSON format and HTTP status codes.
- **RES-04** The HTTP driver MAY allow a primary query, mutation, or
  subscription setup to stage application response headers. Header names and
  values MUST be validated at assignment, supporting both replacement and
  explicit append, with each cookie emitted as a separate `Set-Cookie` field.
  The transport owns status, framing, content type and encoding, `ETag`, `Age`,
  `Last-Event-ID`, `Pragma`, trace, and SSE fields.
  - For unary calls, ordinary staged fields are published only on `ok` after
    serialization, LIM-02, and RES-02 succeed. For subscriptions, they are
    published when setup succeeds and sealed before polling items.
  - A field scoped to a middleware rejection applies only to a
    `middleware_error` with that exact 4xx status; all other staged writes are
    discarded. Cache-directive headers (`Cache-Control`, `CDN-Cache-Control`,
    targeted `*-CDN-Cache-Control`, `Surrogate-Control`, `Expires`,
    `X-Accel-Expires`, `Edge-Control`) MUST be rejected when staged on a
    middleware rejection scope.
  - Staged fields MUST be sealed before optional inline reads, which MUST NOT
    receive a writable handle. Any `Set-Cookie` strips cache-directive headers,
    requires `Cache-Control: private, no-store`, skips inline single-flight
    reads, and preserves all invalidation metadata (SFM-04).
  - Staged cache-directive headers are honored ONLY on `GET` queries returning a
    full `ok` envelope without `Set-Cookie`, and MUST be stripped on `POST`,
    subscriptions, `unchanged: true` responses (FRESH-02), `Set-Cookie`, and
    errors. Staged `Vary` values MUST merge with transport-managed `Vary`
    entries (deduplicated case-insensitively, canonicalizing any list containing
    `*` to `*`).
  - When an eligible `GET` query is HTTP-cacheable (via `Cache-Control` without
    `no-store`, or via a CDN cache-directive header such as `CDN-Cache-Control`
    or `*-CDN-Cache-Control` without `no-store`), the server emits a weak
    full-body `ETag` (`W/"<hash>"` over the complete serialized JSON envelope),
    answers a matching RFC 9110 §13.1.2 `If-None-Match` precondition with a
    bodyless `304 Not Modified` (omitting `Content-Type` and `Content-Length`
    while preserving `ETag`, cache directives, `Vary`, and staged headers), and
    omits `X-Rspc-Trace-Id`.

### Single-flight mutations

A client MAY offer query inputs alongside a mutation so the server can return
fresh query data in the same response.

```json
{
  "input": 1,
  "refresh": [
    {
      "path": ["todos", "list"],
      "input": false,
      "tags": ["AppTag/Todos/Bucket/false"]
    }
  ],
  "maxReads": 1,
  "timeoutMs": 75
}
```

```json
{
  "type": "ok",
  "data": null,
  "change": { "tags": ["AppTag/Todos/Bucket/false"] },
  "refreshed": [
    {
      "index": 0,
      "data": [],
      "fresh": { "etag": "...", "tags": ["AppTag/Todos/Bucket/false"] }
    }
  ]
}
```

- **SFM-01** The client opts in by sending `refresh`. Each offer has a
  segmented `path` (a nonempty array of nonempty router segments in order;
  literal dots stay within their segment), an explicit `input`, and optional
  freshness fields `etag`, `tags`, `pages` (positive integer; `0` is invalid),
  and `etags` (FRESH-06). Unknown candidate fields are rejected as invalid
  offers. Credentials remain in HTTP headers. Only a mutation with `refresh`
  MAY include `maxReads` (maximum matching reads to attempt) and `timeoutMs`
  (total optional read budget in milliseconds after the write), both optional
  unsigned 64-bit JSON integers. Omission leaves server limits in force; zero
  disables reads. Malformed framing produces `400 BadInput` before dispatch.
  The `refresh` array, optional integers, and their JSON field markers
  (`,"refresh":`, `,"maxReads":`, `,"timeoutMs":`) MUST together fit within
  8,192 UTF-8 bytes; excess bytes produce `413 PayloadTooLarge`. All other
  request bytes count against IN-05. A server with SFM disabled MUST ignore
  well-formed offers within this allowance. The server inspects at most the
  first 32 offers, skipping invalid entries while preserving indices.
  Client-side offer caps are local and never appear on the wire.
- **SFM-02** Inline reads run only after a successful mutation passes RES-02,
  its response (including `change`) fits LIM-02, and mutation permits and
  supervision have ended. Both the mutation and target query MUST opt in.
  Offers match against freshness `change.tags` (FRESH-04) using target static
  reads or candidate `tags`, EXCEPT that any match against `change.evict` (via
  candidate `tags` or target static reads) MUST suppress inline refresh
  (FRESH-05). JSON object key order has no effect; missing keys and explicit
  `null` differ. Ambiguous inputs are skipped, and identical
  `(path, input, pages)` offers are deduplicated by keeping only the first
  index.
- **SFM-03** Each inline read MUST execute a query with a fresh context cloned
  from a root context snapshot captured before mutation middleware ran (skip
  reads if cloning fails). Every declared context key of the target query,
  including optional ones, MUST also be declared by the mutation; the server
  re-parses those values from the same HTTP request and runs the query's
  middleware, input checks, and limits. After matching, deduplication, and
  eligibility checks, the server attempts reads in offer order up to the
  smaller of the server limit and `maxReads`, bounded by the shorter of the
  server read deadline and `timeoutMs`. Reads are skipped when capacity is
  exhausted or the server is shutting down, and cancelled if the client
  disconnects. Default reference-server limits (configurable): 32 matches, 2
  concurrent reads per mutation, 64 shared read slots per endpoint, and 100 ms
  total read time after the write.
- **SFM-04** All `change` metadata MUST be preserved. Only an `ok` mutation MAY
  carry `refreshed`. Each entry contains the zero-based offer `index`, optional
  `fresh` metadata (FRESH-01), and one of `data` (which MAY be `null`),
  `unchanged: true` (FRESH-06), or `pages` (cursor-chained infinite pages per
  FRESH-07). Entry order has no meaning; omit `refreshed` when empty. Responses
  containing inline reads MUST set `Cache-Control: private, no-store`.
  Additional bytes including framing MUST fit within both the configured
  optional response limit (default 256 KiB) and the remaining space under
  LIM-02. A failed, denied, cancelled, or oversized read MUST NOT alter the
  mutation outcome or drop other successful reads.
- **SFM-05** Inline results belong strictly to their mutation reply. Clients
  MUST NOT replay a write or resume its inline reads. Clients MUST ignore
  malformed, duplicate, out-of-range, unmatched (not triggered by `change`), or
  evicted (FRESH-05) entries. Cache adapters MUST apply inline data only to the
  same unchanged entry and cache identity, discarding results on conflicting
  overlapping writes or intervening cache updates (adapters MAY skip conflict
  tracking for mutations whose generated metadata explicitly marks them
  non-invalidating, but MUST still honor any `change` received on the wire).
  Clients MUST apply tag invalidation or eviction (FRESH-04, FRESH-05) to every
  match that did not receive inline data.

## 6. Subscription responses (SSE)

- **SSE-01** The server awaits subscription context middleware, typed input
  decoding and resolver setup within the setup deadline (LIM-01). Setup
  failure returns JSON (RES-03). On success, the server commits status `200`
  with `Content-Type: text/event-stream` and `X-Accel-Buffering: no` before
  polling the first item, using `Cache-Control: no-cache, no-transform` (or
  `Cache-Control: private, no-store, no-transform` when setting a cookie or
  serving a subscription that is resumable or declares call context). On `GET`,
  `Vary` includes `Last-Event-ID` for a resumable subscription (RESUME-03) and
  every header its call context can arrive in (CTX-05). Once open, the HTTP status stays `200`.
- **SSE-02** Each ordinary subscription frame is `data: <envelope>\n\n`, with
  the JSON envelope on a single line. Ordinary subscriptions MUST NOT emit
  `event:`, `id:`, or `retry:` fields; the envelope `type` field alone
  identifies the frame kind. Resumable subscriptions (Section 6.1) MAY precede
  an `ok` frame's `data:` line with one `id: <event-id>\n` line per RESUME-04,
  and MUST NOT emit `event:`, `retry:`, or `id:` on untracked items or terminal
  frames.
- **SSE-03** A stream contains zero or more `ok` frames followed by one
  terminal frame (`done`, `error`, `middleware_error`, or `failure`).
- **SSE-04** The server emits `done` when the procedure stream ends normally.
- **SSE-05** The first domain error or middleware error is terminal. The server
  emits the `error` or `middleware_error` frame, drops the procedure, and MUST
  NOT emit `done` after it. This includes an error on the first item.
- **SSE-06** A panic, serialization failure, invalid or disallowed emitted event
  ID (RESUME-04), middleware error with status `>= 500`, oversized frame
  (LIM-02), or any other non-domain error after the stream opens is terminal:
  the server emits a `failure` frame with code `Internal` (without an `id:`
  field) and drops the procedure. On graceful shutdown (LIM-04), the server
  emits a terminal `failure` frame with code `Unavailable` (without an `id:`
  field) and drops the procedure. The server MUST NOT emit `done` after a
  `failure` frame. Only `Internal` and `Unavailable` can occur inside a stream.
- **SSE-07** After sending the terminal frame, the server closes the response
  body and sends no further bytes.
- **SSE-08** A response body that ends without a terminal frame is an
  incomplete stream, not a normal completion.
- **SSE-09** The default keepalive interval is 15 seconds (configurable). After
  opening SSE, the server sends the comment `: keepalive\n\n` after each idle
  interval. Comments do not affect stream state.

### 6.1 Resumable procedure subscriptions

A subscription procedure MAY opt into resumability by accepting `LastEventId`
and yielding `Tracked<T>` items. Applications own replay storage, retention,
ordering, and cursor-expiry semantics; `rspc` defines only the typed wire
contract and cursor transport.

- **RESUME-01** Resumability is opt-in per subscription procedure. Exported
  TypeScript bindings and operation manifests record `resumable: true` on
  resumable subscriptions while keeping `output` as the underlying item type
  `T` (never wrapping the JSON payload in `{ id, data }`). Toggling resumability
  changes `contractHash`.
- **RESUME-02** Every wire event ID (outgoing `Last-Event-ID` / `lastEventId`
  and emitted `id:` / `eventId`) MUST be 1–1,024 UTF-8 bytes consisting solely
  of ASCII characters `[A-Za-z0-9._~:+/=-]`. Whitespace, commas, CR, LF, NUL,
  and non-ASCII bytes are forbidden. Neither client nor server trims or
  normalizes event IDs. Event ID size is bounded independently of LIM-02.
- **RESUME-03** On HTTP (`GET` and `POST`), clients supply the resume cursor in
  a single `Last-Event-ID` request header. At ORD-01 step 5a (after input
  framing and before call context, admission, and context construction), the
  server MUST reject duplicate `Last-Event-ID` headers, values failing
  RESUME-02, or any `Last-Event-ID` header sent to a query, mutation, or
  non-resumable subscription with `400 BadInput` without echoing the raw value.
  Resumable procedures MUST set `Cache-Control: private, no-store` on non-SSE
  responses, `Cache-Control: private, no-store, no-transform` on open SSE
  responses, and include `Last-Event-ID` in `Vary` on `GET`. `last-event-id` is
  reserved for call context (CTX-01) and `ResponseMeta` (RES-04).
- **RESUME-04** On HTTP SSE, a tracked `ok` item emits
  `id: <event-id>\ndata: <envelope>\n\n`; untracked items and all terminal
  frames (`done`, `error`, `middleware_error`, `failure`) omit `id:`. On Tauri
  IPC, tracked `ok` frames carry top-level `"eventId": "<event-id>"`; untracked
  items, terminal frames, and unary frames omit it. An emitted event ID failing
  RESUME-02 or emitted by a non-resumable or unary procedure MUST fail with a
  fixed `Internal` envelope (with no event ID) and drop the producer.
- **RESUME-05** Clients MUST validate outgoing `lastEventId` locally against
  RESUME-02, rejecting invalid values with a local `BadInput` framework error
  (no `status`) without dispatching a request. HTTP clients MUST strip any manual
  `Last-Event-ID` header from transport or per-call `headers` before setting the
  authoritative `lastEventId` option. Clients MUST reject incoming frames with
  empty, whitespace-padded, malformed, oversized, duplicate `id:`, ID-only,
  non-string, terminal, or unary event IDs as a non-reconnectable `transport`
  error without advancing the cursor. Untracked items MUST NOT inherit a prior
  event ID, and duplicate or replayed event IDs MUST be delivered in arrival
  order without automatic deduplication. Clients MUST invoke `onEventId` and
  advance stored cursors ONLY after frame parsing, codec decoding, and `onData`
  complete without throwing while the stream remains open.
- **RESUME-06** Expired or unknown cursors have no framework failure code:
  applications either reject during setup with a typed domain error (HTTP `422`
  before SSE opens) or emit an in-band application reset item with a fresh
  event ID. Raw clients do not auto-reconnect (CLIENT-10). Higher-level hooks
  (such as `@rspc/tanstack-query`) automatically send the last committed event
  ID on reconnect for the same logical subscription identity, allow custom
  reconnect policies to override or clear the cursor (`{ delay, lastEventId }`,
  with `null` clearing even a stale seed), reset tracked cursors when
  subscription identity changes, and reset exponential reconnect backoff only
  after an active connection remains healthy for a stability window (30 seconds)
  rather than on each emitted item.

## 7. Order of checks

- **ORD-01** For procedure calls, the server runs these checks in order and
  returns the first failure:

  | Step | Check                                                | Failure                                 |
  | ---- | ---------------------------------------------------- | --------------------------------------- |
  | 1    | Path matches a key (HTTP-01)                         | `404 NotFound`                          |
  | 2    | Method permitted for the kind                        | `405 MethodNotAllowed`                  |
  | 3    | `POST` content type (IN-03)                          | `415 UnsupportedMediaType`              |
  | 4    | `POST` body size (IN-05)                             | `413 PayloadTooLarge`                   |
  | 5    | JSON and offer framing (IN-02, IN-04, IN-06, SFM-01) | `400 BadInput` or `413 PayloadTooLarge` |
  | 5a   | `Last-Event-ID` valid and allowed (RESUME-03)        | `400 BadInput`                          |
  | 6    | Call context valid (CTX-03)                          | CTX-04 or `500 Internal`                |
  | 7    | Context build succeeds                               | `500 Internal`                          |
  | 8    | Context middleware continues (CORE-05)               | `middleware_error` or `500 Internal`    |
  | 9    | Input deserializes (IN-07)                           | `400 BadInput`                          |
  | 10   | Capture versioned query head (FRESH-01)              | `500 Internal`                          |
  | 11   | Run typed layers and resolver or set up stream       | RES-01 to RES-03 or Sec. 6              |

  During graceful shutdown, new requests are rejected immediately with
  `503 Unavailable` before step 1 (LIM-04).

- **ORD-02** Steps 1 to 5a MUST NOT execute application code. Step 6 runs only
  pure call context parsers and executes before mutation concurrency limits
  and the context function.
- **ORD-03** A panic in application code or a call context parser MUST NOT
  drop the connection without a response or crash the server; it MUST be
  converted into `Internal` (RES-01 or SSE-06).

## 8. Call context

Call context is transport-neutral. A declaration names a key, whether it is
sensitive, and how to parse a raw value. It knows nothing about headers or
authentication schemes. How values travel is configured per transport.

- **CTX-01** A procedure MAY declare zero or more call context keys, each
  required or optional. A key is 1 to 64 ASCII bytes matching
  `[a-z](?:[A-Za-z0-9]|[-_.](?=[A-Za-z0-9]))*` (starts with `a-z`, ends with
  `A-Za-z0-9`, optional single interior `-`, `_`, or `.` separators), is not a
  reserved JavaScript identifier, and is unique across the router together with
  its sensitivity. Router construction MUST reject invalid keys, a key taken
  twice in one chain, and conflicting declarations of a key. Keys are sensitive
  unless declared otherwise. Generated bindings record sensitivity, so that
  TypeScript accepts only a provider with a separate public ID for a sensitive
  key and its value cannot enter a cache key.
- **CTX-02** Tauri IPC sends raw values by key (IPC-01). HTTP sends them
  exclusively in request headers, as mapped by the server's `HttpPlan`. The
  server MUST NOT read them from query parameters, JSON bodies, or cookies.

  | Mapping    | Request header                  | Missing or invalid |
  | ---------- | ------------------------------- | ------------------ |
  | bearer     | `Authorization: Bearer <value>` | `401`              |
  | API key    | a declared header               | `401`              |
  | header     | a declared header               | `400`              |
  | (unmapped) | `x-rspc-ctx-<kebab-key>`        | `400`              |

  An unmapped `clerkAuth`, `clerk_auth`, or `clerk.auth` travels in
  `x-rspc-ctx-clerk-auth` (with `_` and `.` normalized to `-`, and header
  collisions rejected when building the plan). A sensitive key
  MUST be mapped explicitly, if only to its default header. Building the plan
  MUST fail for an unmapped sensitive key, a mapping of an undeclared key, two
  keys in one header, and a declared header name that is not a lowercase RFC 9110
  token or is reserved (Fetch forbidden headers, `cookie`, `content-type`,
  `accept`, `last-event-id`, conditional and cache headers, `proxy-*`, `sec-*`,
  `x-rspc-*`). The plan also yields the header names for CORS and generated
  bindings. A plan MAY cover keys that only file routes declare. Bindings
  exported from a plan carry `httpPlanHash` (`"http-v1-"` and 24 lowercase hex
  digits), a digest of the methods and context keys of every procedure, of the
  header, scheme and sensitivity of every key, and of which keys only file routes
  use. `contractHash` stays independent of the transport.

- **CTX-03** At ORD-01 step 6, the server prepares every declared key:
  - An absent required value is missing. An absent optional value supplies
    `None`. An invalid optional value MUST NOT degrade to `None`.
  - On every transport a value MUST be nonempty printable ASCII without
    surrounding spaces and at most 16 KiB. A call MUST NOT carry more than 64
    entries or 64 KiB of keys and values.
  - `parse` receives the raw value. HTTP strips the case-insensitive `Bearer `
    prefix of a bearer mapping first. A header without the prefix, or with the
    prefix applied twice, is invalid.
- **CTX-04** A failed check sends a `failure` envelope with code `BadContext`:

  ```json
  {
    "type": "failure",
    "code": "BadContext",
    "reason": "missing",
    "key": "clerkAuth",
    "message": "missing required context 'clerkAuth'"
  }
  ```

  `reason` is `missing`, `invalid`, `duplicate`, `unknown` or `too_large`. `key`
  is present only if the failure concerns one declared key. An undeclared key
  (`unknown`) omits it. Neither `key` nor `message` may echo undeclared key names
  or values. On HTTP, `missing` and `invalid` have the status of the key's
  mapping (CTX-02), and sensitivity does not affect it. All other reasons have
  status `400`. IPC failures have no status. A panicking parser becomes
  `Internal` (ENV-06). Parsers cannot choose a status, because verification
  belongs in middleware.

- **CTX-05** Every non-SSE HTTP response for a procedure declaring call context
  MUST default to `Cache-Control: private, no-store` (honoring an explicitly
  staged `Cache-Control` only on a cache-eligible `GET` query per RES-04), and
  every open SSE response MUST set `Cache-Control: private, no-store, no-transform`.
  On `GET`, both (including `304 Not Modified`) MUST merge the header of every
  key the procedure declares into `Vary`.
- **CTX-06** A client MUST resolve transport headers and the providers of all
  declared keys concurrently once per attempt, passing the call's `AbortSignal`
  to each `value({ signal })` callback. Providers return raw values. The client
  frames a bearer value and MUST locally reject one that already carries the
  prefix. If a transport or per-call header has the name of any key the router
  declares, the client MUST reject the call locally with `BadContext`, even if
  the procedure does not declare that key. Otherwise the server could see an
  identity that the cache key does not contain. Inline single-flight queries
  re-authorize against the received request headers; follow-up HTTP fetches
  resolve providers again.
- **CTX-07** If a `value()` callback throws or rejects on a unary call, the
  client rethrows that error unchanged (or the abort reason if aborted). If it
  resolves to `null`, `undefined` or an empty string, the client MUST reject
  locally with `BadContext` (`missing`), also for an optional key. Omitting the
  value would cache an anonymous result under the provider's ID. Only an explicit
  `null` binding calls anonymously. A value that violates CTX-03 MUST be rejected
  locally without echoing it. Calls that lack a binding reject like any other
  call that could not be sent. They MUST NOT throw synchronously. A middleware
  rejection during subscription setup carries its HTTP status (RES-03); a later
  `middleware_error` frame retains the open stream's status `200` (SSE-01).
  Clients SHOULD inspect `kind === "middleware"` and the typed error payload.

## 9. Cancellation, limits, and shutdown

- **CANCEL-01** By default, closing the client connection before the response
  completes drops the procedure. A server MAY configure mutations (at the
  endpoint, router, or procedure level) to run to completion after disconnect
  (supervised mutations).
- **CANCEL-02** The server detects a closed connection no later than its next
  write, dropping an idle open subscription within one keepalive interval.
- **CANCEL-03** The HTTP profile has no cancel message; closing the connection
  cancels the call.
- **LIM-01** A server MAY enforce a unary execution timeout (at the endpoint,
  router, or procedure level; narrower scopes override outer defaults). Expiry
  drops the procedure and returns `504 Timeout`. Subscription setup has a
  separate finite cooperative deadline (default 15 seconds, configurable) from
  before context construction (ORD-01 step 7) until setup completes; expiry
  drops setup and returns `504 Timeout`. The setup deadline never applies to
  stream items.
- **LIM-02** A server MAY enforce a maximum serialized byte size for unary
  responses and SSE event payloads (default 8 MiB; configurable at the
  endpoint, router, or procedure level). Exceeding the limit drops the
  procedure and sends `500 Internal` (RES-01) or a terminal `Internal` frame
  (SSE-06). A committed mutation's bounded `change` object is exempt from
  LIM-02 so cache convergence is never lost because of a response-size cap; if
  a committed mutation's `data` exceeds LIM-02, the server still publishes the
  change and attaches `change` to the `Internal` failure frame.
- **LIM-03** A server MAY cap concurrent mutations (at the endpoint, router, or
  procedure level). Reaching the limit rejects new mutations without executing
  them and returns `503 Unavailable`.
- **LIM-04** During graceful shutdown, the server rejects new calls and pending
  subscription setups with `503 Unavailable`. It terminates active procedure SSE
  subscriptions with a terminal `Unavailable` frame (SSE-06) and drops them,
  closes active change-feed streams (FRESH-08, FRESH-10) with clean EOF so
  clients reconnect to a healthy instance, and waits for in-flight supervised
  mutations to finish before shutdown completes.

## 10. Client rules

- **CLIENT-01** Queries use `GET` by default and MAY use `POST`. Mutations use
  `POST`. Subscriptions use `GET` or `POST`. On `GET`, `null` or `undefined`
  input omits the `input` query parameter; otherwise the URL appends
  `?input=` + `encodeURIComponent(JSON.stringify(input))`. On `POST`, the
  client sends `Content-Type: application/json` with body `{"input":…}`
  (IN-04), serializing `input ?? null`. Mutations MAY include SFM-01 offers.
- **CLIENT-02** Subscriptions MUST use `fetch` and parse the response
  `ReadableStream` as Server-Sent Events. Clients MUST NOT use `EventSource`.
- **CLIENT-03** If response `Content-Type` is `text/event-stream`, the client
  reads SSE frames (Section 6); otherwise it reads the full body as a single
  envelope. A subscription request can receive either format (RES-03). If a
  query or mutation receives `text/event-stream`, the client cancels the body
  and reports a `transport` error.
- **CLIENT-04** An `ok` envelope is a successful result. Every other outcome is
  an `RspcError` with a `kind` field:

  | `kind`       | Case                                                                                                   | Fields                       |
  | ------------ | ------------------------------------------------------------------------------------------------------ | ---------------------------- |
  | `domain`     | `error` envelope                                                                                       | `error`, `status`            |
  | `middleware` | `middleware_error` envelope                                                                            | `error`, `status`            |
  | `framework`  | `failure` envelope (or local call context failure per CTX-07)                                          | `code`, `message`, `status`  |
  | `transport`  | `fetch` rejects; invalid envelope; unknown `type`; `done` outside a stream; incomplete stream (SSE-08) | `cause`, `status` (if known) |

- **CLIENT-05** The envelope determines the error kind; the HTTP status is
  recorded in `status` without altering error classification. A body that is
  not a valid envelope (such as a proxy HTML error page) produces a `transport`
  error.
- **CLIENT-06** A `failure` envelope whose `code` is not listed in ENV-04
  remains a `framework` error preserving the received `code`.
- **CLIENT-07** The client passes the caller's `AbortSignal` to `fetch`. On
  abort, the client MUST NOT wrap the abort in `RspcError`: a query or mutation
  rejects with the exact abort value from `fetch` or the body read, and a
  subscription delivers no further callbacks.
- **CLIENT-08** The client cancels the response body reader when a subscription
  aborts, unsubscribes, receives a terminal frame, or encounters a transport
  error (closing the connection per CANCEL-01), and ignores any bytes after a
  terminal frame.
- **CLIENT-09** On procedure subscriptions (Section 6), the client ignores SSE
  comments and `event` and `retry` fields. It parses and validates SSE `id:`
  fields per RESUME-04 and RESUME-05. (Change-feed streams in Section 11.4 use
  `event` and `id`.)
- **CLIENT-10** For unary procedures and procedure subscriptions, the raw
  client MUST NOT automatically retry or reconnect. Higher-level callers such
  as UI hooks MAY reconnect after disconnect, re-resolving request metadata on
  each attempt. For ordinary subscriptions, each attempt implies no replay or
  deduplication; for resumable subscriptions (Section 6.1), hooks send the last
  committed event ID per RESUME-06. (The change-feed client in Section 11.4
  auto-reconnects with cursor replay unless disabled.)
- **CLIENT-11** The client MUST be safe during server-side rendering: it holds
  no module-level mutable state, touches no globals at import time, and MUST
  NOT rely on `window`, `document`, or `EventSource`. Callers MAY supply a
  custom `fetch`; otherwise the client reads `globalThis.fetch` on each call.

## 11. Cache Freshness (Tags, ETags, Infinite SFM, and Change Feed SSE)

Procedures and routers MAY opt into cache freshness without changing the
envelope shape of plain RPC calls (procedures without freshness emit no
`fresh`, `change`, or `unchanged` fields).

### 11.1 Query Freshness (`fresh`) & Conditional `X-Rspc-Etag`

- **FRESH-01** When freshness is enabled on a query, its confirmed `ok`
  envelope carries a `fresh` object:

  ```json
  {
    "type": "ok",
    "data": { "id": 1, "done": false },
    "fresh": {
      "scope": "tenant:acme",
      "rev": "a1b2c3d4e5f60718:4",
      "tags": ["AppTag/Todos/Id/1"],
      "etag": "9f86d081884c7d659a2feaa0",
      "maxAgeMs": 30000
    }
  }
  ```

  - `etag` is a deterministic 96-bit SHA-256 hex content hash of the serialized
    `data` JSON, used for RPC conditional requests via `X-Rspc-Etag` (FRESH-02).
    Default `no-store` HTTP responses MUST NOT emit `fresh.etag` as a standard
    HTTP `ETag` response header (it hashes only `data`, not the full HTTP
    envelope; opt-in cacheable `GET` queries emit a weak full-body `ETag` per
    RES-04).
  - Include `scope` whenever the call has a scope. Include `rev`
    (`<epoch>:<seq>`) when the call has a scope, a change log is configured
    and the query is not marked unversioned.
    Scoped query responses default to `Cache-Control: private, no-store`
    (RES-01, RES-04).
  - A server with a change log MUST explicitly select a partition or leave
    the call unscoped. There is no implicit shared partition. An unscoped
    call is unversioned. The same scope MUST be used for dependency
    recording, transactional changes and response metadata.
  - For a scoped, versioned query, capture `rev` from the resolved scope at
    ORD-01 step 10 so `data_snapshot >= rev`. This also applies independently
    to each inline read and each page of an infinite refresh (SFM-03).
  - `tags` are `/`-delimited canonical hierarchical paths (`%2F`-escaped).
    `"*"` is the universal wildcard.
  - `maxAgeMs` is omitted unless the query declares a static or dynamic
    freshness TTL.

- **FRESH-02** A query request (`GET` or `POST`) MAY send `X-Rspc-Etag: <etag>`.
  When the computed response `etag` matches, the server returns `200 OK` with
  an unchanged envelope omitting `data`:

  ```json
  {
    "type": "ok",
    "unchanged": true,
    "fresh": { "scope": "...", "rev": "...", "tags": ["..."], "etag": "..." }
  }
  ```

  Using the dedicated `X-Rspc-Etag` header keeps `200 OK { unchanged: true }`
  strictly separate from RFC 9110 §13.1.2 `If-None-Match` (`304`/`412`) HTTP
  precondition semantics. Servers MUST NOT treat `If-None-Match` as a
  `200 { unchanged: true }` trigger. Because `unchanged: true` omits `data`, the
  HTTP server MUST strip any staged cache-directive headers, force
  `Cache-Control: private, no-store`, and omit HTTP `ETag` on `unchanged: true`
  responses so partial envelopes cannot enter shared caches. Clients preserve
  the exact cached value
  reference on `unchanged: true`. After a manual optimistic cache write, the
  client MUST suppress `X-Rspc-Etag` until fresh server data is committed (or
  rolled back to a deeply identical prior value).

### 11.2 Mutation Changes (`change`) & Evictions (`evict`)

- **FRESH-03** When a freshness-enabled mutation succeeds with `ok` and records
  write or eviction tags, its `ok` envelope carries a `change` object:

  ```json
  {
    "type": "ok",
    "data": { "id": 1, "done": true },
    "change": {
      "scope": "tenant:acme",
      "from": "a1b2c3d4e5f60718:4",
      "rev": "a1b2c3d4e5f60718:5",
      "tags": ["AppTag/Todos/Id/1", "AppTag/Todos/Bucket/true"],
      "evict": ["AppTag/Notice"]
    }
  }
  ```

  Uncommitted failed mutations MUST NOT record changes or advance the scope
  revision. If a mutation already committed changes before failing (for
  example, transactional `ChangeLog` persistence followed by a post-commit
  domain/middleware error or LIM-02 response-size failure), the server MAY
  attach that committed `change` object to the `error`, `middleware_error`, or
  `failure` envelope; clients MUST reconcile cache state from `change` before
  propagating the error and MUST NOT run single-flight reads for non-`ok`
  responses.

  If a handler supplies a committed event for an unscoped mutation, the
  server MUST omit `scope`, `from` and `rev`, widen `tags` to `["*"]` and
  preserve evictions. An event cannot establish a scope for the call.

  The server budgets 4,096 UTF-8 bytes for the compact JSON pair
  `[tags, evict]`, counting escaping and delimiters and treating an omitted
  list as `[]`. It widens tags to ancestor paths or `"*"` until the pair fits.
  This budget excludes the scope, revisions and envelope fields.

  When a versioned mutation (carrying `change.scope` and `change.rev`) runs
  single-flight refresh reads (SFM), both server and client MUST skip inline
  slots whose `fresh` metadata is unversioned, from a different scope or epoch,
  or older than `change.rev`, falling back to normal invalidation/refetch. For
  multi-page infinite SFM slots, `fresh.rev` is the minimum certified revision
  across all included pages (or omitted if any page is unversioned).

- **FRESH-04** Tag matching is symmetric hierarchical prefix matching: tag `A`
  matches `B` iff `A == "*"` or `B == "*"` or `A == B` or one is a `/`-delimited
  path prefix of the other.
- **FRESH-05** Tags listed in `change.evict` dominate `change.tags`. Clients
  MUST cancel in-flight fetches, clear cached `data` immediately (`undefined`)
  on mounted observers (keeping observers alive to refetch cleanly without
  displaying evicted values), remove inactive matching entries from cache
  immediately, and MUST NOT refresh evicted entries inline via SFM.

### 11.3 Single-Flight Extensions (`etag`, `tags`, and Infinite Cursor-Chained SFM)

- **FRESH-06** Each SFM `refresh` candidate MAY additionally include:
  - `etag`: client's cached ETag; when unchanged after the mutation, the server
    returns `{"index": i, "unchanged": true, "fresh": {...}}` without
    re-sending `data`.
  - `tags`: client's previously observed dynamic tags for server-side tag
    matching alongside static reads.
  - `pages` (positive integer) and `etags` (array of optional per-page ETags)
    for paginated infinite queries, with `input` set to the client's first
    loaded page cursor.
- **FRESH-07** For an eligible infinite candidate whose requested `pages` is
  within the server's configured infinite-page cap (default 5), the server
  chains cursors across `pages` pages in one round trip and emits an atomic
  slot (candidates requesting more than the cap MUST be refused rather than
  silently truncated so clients fall back to normal invalidation):

  ```json
  {
    "index": 1,
    "pages": [
      { "unchanged": true, "etag": "..." },
      { "data": { "items": [...], "nextCursor": 4 }, "etag": "..." },
      { "unchanged": true, "etag": "..." }
    ],
    "fresh": { "scope": "...", "rev": "...", "tags": ["..."], "etag": "..." }
  }
  ```

  Clients preserve exact object references for unchanged pages and reconstruct
  page cursors.

### 11.4 Live Change Feed Subscription

- **FRESH-08** Applications MAY mount a scoped change-feed procedure
  (`rspc::freshness::change_feed()`) as an ordinary resumable subscription
  procedure (Section 6.1) on any router configured with a change log. The
  procedure inherits the router's normal middleware chain, authorization,
  call context, and `.freshness_scope(...)` selection, and works identically
  across every transport that supports subscriptions (HTTP SSE, Tauri IPC,
  in-process tests). The server MUST NOT trust a client-supplied scope without
  validation. Each connection MUST establish access (via middleware) and resolve
  a non-empty scope before subscribing or reading its change log (if
  `.freshness_scope(...)` yields `None`, the procedure fails with `Internal`).
  Open HTTP SSE responses follow Section 6.1
  (`Content-Type: text/event-stream`,
  `Cache-Control: private, no-store, no-transform`, `Vary: Last-Event-ID`, and
  `X-Accel-Buffering: no`).
- **FRESH-09** The server MUST subscribe to the scope's change log **before**
  reading head or replaying missed events, deduplicating overlapping sequence
  numbers so no committed event is dropped. Clients resume from a previously
  received revision using the standard subscription `Last-Event-ID` resume
  cursor (Section 6.1). If an in-memory change listener unwinds, the server
  unregisters that listener and continues delivering the current event and
  queued events to the remaining listeners in order.
- **FRESH-10** A change-feed subscription yields standard `ok` data frames
  carrying a tagged `ChangeFeedEvent` payload, accompanied by an event ID
  (`id: <rev>` on SSE; `eventId` on IPC) whenever `<rev>` is non-empty:
  - `{"type":"ready","scope":"...","rev":"<epoch>:<seq>"}` emitted on fresh
    connect and as the end-of-replay marker after replaying missed `change`
    events.
  - `{"type":"change","event":{...}}` carrying a serialized `ChangeEvent`
    (`scope`, `from`, `rev`, `tags`, `evict`).
  - `{"type":"resync","scope":"...","rev":"<epoch>:<seq>"}` emitted whenever
    the requested `Last-Event-ID` revision has a mismatched epoch (server
    restart or eviction), exceeds retention, hits a non-contiguous gap, or
    triggers bounded subscriber buffer overflow (emitted with the fresh head
    revision after draining buffered items).
  - On graceful shutdown (LIM-04), the subscription terminates with the
    transport's standard shutdown frame (`{"type":"failure","code":"Unavailable",...}`
    on SSE) so clients reconnect to another healthy instance using their last
    applied revision.
- **FRESH-11** Clients uphold per-scope causal freshness invariants across
  queries, mutations, and live change-feed streams:
  - Incoming changes MUST be deduplicated only by contiguously applied change
    revisions (never by the highest revision observed by an unrelated query), so
    an unrelated query observing a newer revision never swallows an in-flight
    change or eviction.
  - Epoch transitions MUST ignore frames from retired epochs, superseded feed
    connections, lagging handshakes, or regressed same-epoch `resync`
    watermarks, preventing delayed frames across server restarts from
    resurrecting an old epoch or rejecting the live epoch.
  - Once a feed requests replay from `<epoch>:<seq>`, any query response
    arriving later in that epoch with `rev.seq < seq` MUST be rejected as
    causally unmonitored; reconnects MUST dynamically recompute a gap-aware
    replay cursor.
  - Sequence gaps (`from.seq > appliedSeq`), late `ready` watermarks ahead of
    cached queries, epoch transitions, or `ready` arriving while SSR-hydrated
    queries lack freshness metadata MUST trigger conservative
    resynchronization.
  - Query responses whose `fresh.rev` predates a conflicting change or belongs
    to a superseded epoch MUST be rejected **before** cache insertion; if
    retries remain causally stale, the query MUST fail with a retryable
    `transport` error rather than caching stale data.

## 12. Non-goals

The protocol excludes the following features:

- **NG-01** WebSockets. No WebSocket mapping is specified today. One may be added
  later, and a custom transport can already carry this protocol over one
  ([transports](docs/transports.md#custom-transports)).
- **NG-02** Independent batch or multiplexed requests (SFM reads depend on one
  mutation).
- **NG-03** Server-managed replay storage, event buffering, automatic
  deduplication, and raw-client automatic reconnect on arbitrary procedure
  subscriptions (applications own replay logs for resumable subscriptions in
  Section 6.1, and Section 11.4 defines an optional resumable `change_feed()`
  subscription backed by the router's change log).
- **NG-04** Multipart requests and binary responses on the RPC endpoint.
  Standalone [uploads](docs/http-upload.md) and
  [downloads](docs/downloads.md) use separate HTTP routes and bindings. An upload
  answers with the envelopes of a mutation, including `change` (FRESH-03) and, for
  offers sent in its `refresh` part, `refreshed` (SFM-04).
- **NG-05** Stream results from queries or mutations (RES-02).
- **NG-06** Application-controlled HTTP status codes, early response flushes,
  or header mutation after commitment (RES-04 covers staged headers and
  cookies).
- **NG-07** Built-in CORS handling. Applications mount a CORS layer ahead of
  the transport so preflight `OPTIONS` requests are handled before HTTP-04
  applies.

## 13. Examples

```text
GET /rspc/users.get?input=%7B%22id%22%3A1%7D
200  application/json
{"type":"ok","data":{"id":1,"name":"Ada"}}

GET /rspc/users.get?input=%7B%22id%22%3A1%7D   X-Rspc-Etag: 9f86d081884c7d659a2feaa0
200  application/json
{"type":"ok","unchanged":true,"fresh":{"scope":"tenant:acme","rev":"a1b2c3d4e5f60718:4","tags":["AppTag/Users/Id/1"],"etag":"9f86d081884c7d659a2feaa0"}}

POST /rspc/users.create        Content-Type: text/plain
415  application/json
{"type":"failure","code":"UnsupportedMediaType","message":"content-type must be application/json"}

POST /rspc/users.create        Content-Type: application/json        {"input":{"name":""}}
422  application/json
{"type":"error","error":{"code":"NameEmpty"}}

GET /rspc/chat.messages
200  text/event-stream
data: {"type":"ok","data":"hello"}

: keepalive

data: {"type":"done"}

GET /rspc/chat.feed   Last-Event-ID: 41
200  text/event-stream   Cache-Control: private, no-store, no-transform   Vary: Last-Event-ID
id: 42
data: {"type":"ok","data":{"kind":"msg","text":"hi"}}

data: {"type":"ok","data":{"kind":"typing","user":"ada"}}

data: {"type":"done"}

GET /rspc/changes   Last-Event-ID: a1b2c3d4e5f60718:4
200  text/event-stream   Cache-Control: private, no-store, no-transform   Vary: Last-Event-ID
id: a1b2c3d4e5f60718:5
data: {"type":"ok","data":{"type":"change","event":{"scope":"tenant:acme","from":"a1b2c3d4e5f60718:4","rev":"a1b2c3d4e5f60718:5","tags":["AppTag/Users/Id/1"]}}}

id: a1b2c3d4e5f60718:5
data: {"type":"ok","data":{"type":"ready","scope":"tenant:acme","rev":"a1b2c3d4e5f60718:5"}}
```
