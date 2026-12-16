# rspc protocol, version 3

The [sans-I/O core](crates/protocol) defines one call across HTTP/SSE,
Tauri IPC and Rust's in-process test caller. The HTTP profile keeps version
2's wire format. Tauri requires matching versions of the plugin and
`@rspc/tauri`. Clients MUST NOT retry a write to detect the server version.

The keywords `MUST`, `MUST NOT`, `SHOULD`, and `MAY` have the meanings
in RFC 2119. Rule IDs are stable across versions.

## Shared contract

- **CORE-01** Each call selects one procedure and one input. Drivers resolve
  the kind from the router. If a caller supplies a kind, the driver MUST
  check it before execution. Apply declared admission limits before building
  context. The driver owns timers, cancellation, supervision and I/O.
- **CORE-02** All profiles use the outcomes in ENV-01 and the unary
  cardinality rule in RES-02. Return the mutation's hints only after the
  producer ends successfully. A failed or skipped optional refresh MUST
  preserve the original write and its hints.
- **CORE-03** Once started, a subscription emits zero or more values and
  one terminal outcome. Normal exhaustion emits `done`. The first error or
  failure terminates the stream. Never append `done` after an error.
  Cancellation can stop delivery before the terminal outcome. Drop the
  producer on termination or cancellation, subject to CANCEL-01.
- **CORE-04** Measure the UTF-8 bytes of the JSON envelope, including hints,
  before adding transport framing. Apply LIM-02 to each value or typed error.
  A catchable application panic or serialization failure produces a fixed
  `Internal` envelope. Keep diagnostics local. A panic while dropping a
  producer cannot replace a result that has already been decided.

### Tauri IPC

- **IPC-01** Invoke `plugin:rspc|handle_rpc` with a fresh channel and
  `req` shaped like `{"method":"requestV3","params":{"path":"users.get","kind":"query","input":7}}`.
  Reject older request methods before dispatch. Reject the wrong kind as
  `BadInput`. Procedures that declare HTTP context headers fail with
  `ContextHeader` before context construction. The TypeScript adapter rejects
  per-call HTTP headers and context locally. IPC does not execute inline
  refreshes. Use the invalidation hints to refetch.
- **IPC-02** The command returns `{"type":"started"}` or
  `{"type":"failed","frame":...}`. A failed start sends no channel messages.
  Each frame has the shape `{"status":200,"envelope":{"type":"ok","data":7}}`.
  The status follows RES-01 per frame, with 200 for `done`. An open SSE
  response instead keeps its original HTTP status. Clients buffer early
  subscription frames until the start acknowledgement. The TypeScript
  adapter buffers up to 1,024 frames. On overflow it reports a local
  transport error and sends one abort once registration succeeds.
- **IPC-03** Send `{"method":"abort","params":<channel id>}` to cancel.
  The plugin scopes IDs to the window. Destroying a window cancels its
  remaining calls. Supervised writes can finish without delivering results.

### In-process calls

`TestCaller` takes context directly and accepts explicit header pairs. It
decodes values and domain errors into Rust types, reports typed middleware
failures separately, and retains private diagnostics for local assertions.
It applies declared limits. Dropping a unary test future drops the call.
There is no detached executor or optional refresh work.

`caller.subscribe(ctx, events.at(input))?` checks registration and input
before returning a handle. Use `subscribe_with_headers` to supply context
headers. Async setup starts on the first poll. Each `next().await` drives
the subscription on demand and returns
`Some(Ok(item))`, one terminal `Some(Err(error))`, or `None` at EOF. Reads
after either terminal result return `None`. Dropping a pending read leaves
the handle open. Dropping the handle cancels the subscription.

The handle implements `Stream` and `FusedStream`. Use `handle.collect_up_to(n).await`
to consume at most `n` more items and cancel without waiting for another frame.
Each read can still wait indefinitely. Use `caller.collect(ctx, events.at(input)).await`
only for finite streams. See the [examples](docs/procedure-api.md#testing-live-subscriptions)
for borrowing a stream and setting a deadline.

## HTTP and SSE

The remaining sections specify the HTTP profile. There is no HTTP version
negotiation. HTTP-specific routing, status codes, header handling, SSE
framing, keepalives and shutdown apply to this profile only.

## 1. Terms

These technical names and technical verbs have fixed meanings in this document:

- **Prefix**: the URL path where the server mounts the transport, for example
  `/rspc`.
- **Key**: the dot-joined name of a procedure, for example `users.get`.
- **Kind**: `query`, `mutation`, or `subscription`. The router sets the kind
  when it builds the procedures.
- **Item**: one output value or one error that a procedure produces.
- **Envelope**: one of the JSON objects in Section 4.
- **Application code**: the context function, middleware, resolvers, and their
  `Serialize` and `Deserialize` implementations.
- **Context header**: typed per-call request metadata sent in an HTTP header
  declared by a procedure's middleware chain.
- **Drop** (verb): stop a procedure, stop all polls of its future or stream,
  and run its destructors.

## 2. Routing and methods

- **HTTP-01** The server maps a procedure with key `K` to `{prefix}/{K}`. The
  server gets the single path segment after the prefix and applies
  percent-decoding to it. The server compares the decoded segment byte for byte
  against each procedure key. This comparison is case-sensitive. A client
  cannot call a key that contains `/`.
- **HTTP-02** For every other path under the prefix, the server sends status
  `404` with code `NotFound`. This applies for any HTTP method. Other paths
  include an unknown key, an empty segment, extra segments, and a `/` at the
  end.
- **HTTP-03** Permitted HTTP methods depend only on the procedure kind:

  | Kind           | Permitted methods | `Allow` header value |
  | -------------- | ----------------- | -------------------- |
  | `query`        | `GET`, `POST`     | `GET, POST`          |
  | `mutation`     | `POST`            | `POST`               |
  | `subscription` | `GET`, `POST`     | `GET, POST`          |

- **HTTP-04** For any other HTTP method on a procedure in the router, the
  server sends status `405` with code `MethodNotAllowed`. The server includes
  the `Allow` header from HTTP-03. This includes `HEAD`, `OPTIONS`, `PUT`,
  `PATCH`, `DELETE`, and `GET` on a mutation.
- **HTTP-05** For a `HEAD` request, the server sends the status and headers
  from HTTP-02 or HTTP-04 with an empty body.
- **HTTP-06** The server does not use the `Accept` header. The response format
  depends only on the procedure kind and the result (RES-01, RES-03, SSE-01).

## 3. Input

- **IN-01** Each procedure uses one JSON value as input. If input is not
  present, the server uses `null`.
- **IN-02** On `GET`, the server reads the input from the `input` query
  parameter. The server decodes it as `application/x-www-form-urlencoded` with
  strict percent-decoding and UTF-8 checks. If a `%` escape is incorrect or the
  bytes are not UTF-8, the server sends `400 BadInput`. If `input` is missing
  or empty, the server uses `null`. If the query string contains more than one
  `input` parameter, the server sends `400 BadInput`. The server does not use
  other query parameters. The server does not read the request body.
- **IN-03** On `POST`, the request MUST include a `Content-Type` header. Its
  media type MUST be `application/json` (case-insensitive). The server does not
  use parameters after `;`, for example `; charset=utf-8`. If not, the server
  sends status `415` with code `UnsupportedMediaType`. This check applies even
  when the body is empty. This check is a CSRF guard. An HTML form cannot send
  `application/json`, and a cross-origin `fetch` causes a CORS preflight.
- **IN-04** On `POST`, the body MUST be a JSON object with exactly one
  `input` field, including `{"input":null}` for unit. A mutation MAY also have
  one `refresh` array with optional sibling fields `maxReads` and `timeoutMs` (SFM-01).
  Empty bodies, duplicate or unknown envelope fields and other shapes give
  `400 BadInput` before application code runs.
  Preserve the original JSON of `input` for typed deserialization. Ignore
  the query string.
- **IN-05** The default body limit is 2 MiB (2,097,152 bytes). You can change
  this limit. If a body is larger than the limit, the server sends status `413`
  with code `PayloadTooLarge`. If `Content-Length` is larger than the limit,
  the server rejects the request and does not read the body. The server MUST
  NOT buffer more bytes than the limit. For every mutation the initial
  limit includes the separate SFM-01 allowance, even when SFM is disabled.
  Check the base limit again after decoding the envelope.
- **IN-06** Non-empty input MUST be UTF-8 text that contains one JSON value
  (RFC 8259). The server permits optional whitespace before or after the value. If not,
  the server sends status `400` with code `BadInput`. Input that contains only
  whitespace is not empty and gets `400 BadInput`. If the server gets an error
  when it reads the request body, it sends `400 BadInput`. Examples include
  incorrect chunk framing and an incomplete body. The HTTP layer can reject
  incorrect HTTP framing before routing, for example non-numeric
  `Content-Length` or non-UTF-8 URI bytes. In those cases, the HTTP layer MAY
  send a plain `400` response with no envelope.
- **IN-07** The server deserializes the JSON value into the input type of the
  procedure. If deserialization fails, the server sends status `400` with code
  `BadInput`. The server completes this check before it sends any response byte
  for every kind. `BadInput` MUST NOT occur inside an SSE stream.

## 4. Envelope

- **ENV-01** Each JSON response body and each SSE `data` payload is one
  envelope:

  | `type`             | Shape                                         | Meaning                                    |
  | ------------------ | --------------------------------------------- | ------------------------------------------ |
  | `ok`               | `{"type":"ok","data":<T>}`                    | One output value from the procedure.       |
  | `error`            | `{"type":"error","error":<E>}`                | One typed error from the procedure.        |
  | `middleware_error` | `{"type":"middleware_error","error":<M>}`     | One typed error from a middleware layer.   |
  | `failure`          | `{"type":"failure","code":<C>,"message":<S>}` | The framework could not complete the call. |
  | `done`             | `{"type":"done"}`                             | The stream ended normally.       |

- **ENV-02** The server sends only the keys shown in ENV-01 and the optional
  `invalidations` (INV-01) and `refreshed` (SFM-04) fields. The `data` and `error` keys MUST
  be present even when their value is `null`.
- **ENV-03** `<E>` is the serialized domain error value of the procedure. `<M>`
  is the serialized error value of a middleware layer. The server MUST NOT
  create an `error` or `middleware_error` envelope by itself.
- **ENV-04** The `code` value is one of the codes in this table.

  | `code`                 | HTTP status | `message`                               |
  | ---------------------- | ----------- | --------------------------------------- |
  | `NotFound`             | `404`       | `procedure not found`                   |
  | `MethodNotAllowed`     | `405`       | `method not allowed`                    |
  | `UnsupportedMediaType` | `415`       | `content-type must be application/json` |
  | `PayloadTooLarge`      | `413`       | `request body too large`                |
  | `BadInput`             | `400`       | changes, refer to ENV-05                |
  | `ContextHeader`        | `400`–`499` | changes, refer to CTX-04                |
  | `Internal`             | `500`       | `internal server error`                 |
  | `Timeout`              | `504`       | `procedure timed out`                   |
  | `Unavailable`          | `503`       | `service unavailable`                   |

- **ENV-05** The `BadInput` message is text for humans. The server builds it
  only from the request input and the deserializer error. Its text is not
  stable across versions.
- **ENV-06** `Internal` applies to these failures:
  - A context build failure.
  - A panic in application code or a context header parser.
  - A context header parser error or middleware error with status `>= 500`.
  - A failure to serialize a value, a domain error, or a middleware error.
  - A serialized response or SSE frame larger than the configured response limit (LIM-02).
  - A failure to obey RES-02.
  - Any other error that is not a domain error, not a middleware error, not `ContextHeader`, and not `BadInput`.

  Its `message` is always the constant in ENV-04. Panic payloads, error
  sources, type names, and backtraces MUST NOT be in any response. The server
  SHOULD log them.
- **ENV-07** The `message` field is for humans. Clients MUST NOT use `message`
  to select program logic.

## 5. Query and mutation responses

- **RES-01** For a query or a mutation, the server sends one JSON response. The
  response includes `Content-Type: application/json`, `Cache-Control: no-store`
  (or `Cache-Control: private, no-store` per RES-04, CTX-05 or SFM-04), and one envelope in the
  body. The HTTP status is `200` for `ok`, `422` for `error`, `400`–`499`
  (default `422`) for `middleware_error`, and the ENV-04 status for `failure`.
  The server completes serialization of the full body before it sends the
  status.
- **RES-02** A query or a mutation MUST produce one item. A query or a mutation
  does not support `rspc::Stream`.
  - If the first item is a domain error or middleware error, the server sends
    the error response immediately and drops the procedure.
  - If the first item is a value, the server polls the stream one more time. If
    the stream ends, the server sends `200`. If the stream produces a second
    item of any type, the server drops the procedure and sends `500 Internal`.
  - If the stream produces no items, the server sends `500 Internal`.
- **RES-03** Failures in ORD-01 steps 1 to 8 and failures during subscription
  setup (SSE-01) use the RES-01 JSON format and HTTP statuses.
- **RES-04** The HTTP driver MAY let a primary query, mutation or subscription setup stage
  application headers. Validate names and values at assignment. Support
  replacement and explicit append. Emit each cookie as a separate `Set-Cookie`
  field. The transport owns status, framing, content type and encoding,
  cache controls, `Vary`, trace and SSE fields.
  - For unary calls, publish ordinary fields only on `ok` after serialization,
    LIM-02 and RES-02 succeed. For subscriptions, publish them when setup
    succeeds and seal them before polling items.
  - A field scoped to a middleware rejection applies only to
    `middleware_error` with that exact 4xx status. Discard all other writes.
  - Seal the fields before optional reads. Optional reads MUST NOT
    receive a writable handle. Any `Set-Cookie` requires
    `Cache-Control: private, no-store`. Skip inline reads on cookie or identity
    changes and keep all invalidation hints (SFM-04).

### Mutation invalidation

- **INV-01** Only a successful mutation MAY include `invalidations` in its
  `ok` envelope. Omit the field when there are no hints. The hints count
  towards the response limit (LIM-02). They apply only to the calling client.

  ```json
  {"type":"ok","data":{"id":7},"invalidations":[{"path":["users","get"],"input":7},{"path":["users","list"]}]}
  ```

- **INV-02** Each entry identifies one query. Its `path` is a nonempty array
  of nonempty router segments in order. A literal dot stays in its segment.
  An `input` value selects that exact JSON input, including `null`. Without
  `input`, the entry selects all inputs unless narrowed by INV-04. The server
  MUST NOT send credentials or context headers in a hint. It SHOULD combine
  duplicate entries and omit exact inputs covered by a whole-query entry.
- **INV-03** Clients MAY ignore hints. A client that uses them MUST restrict
  them to the calling API and matching cache identities. A hint grants no
  permission to read data. Each refetch is a new query with its own context.
  A malformed hint or a failed refresh MUST NOT turn a successful mutation
  into an error or cause the client to retry the mutation.
- **INV-04** A server MAY narrow a family hint with `collectionV1`, a
  nonempty object mapping top-level JSON input fields to strings, booleans
  or integers in the range ±(2^53 − 1). Omit `input`. The segmented query
  path names the family. For example, the following hint covers every
  cursor in one list, even pages that previously returned no items.

  ```json
  {"path":["todos","list"],"collectionV1":{"project":"B","done":true}}
  ```

  Match all named fields by equality, ignoring extra input fields. If the
  projection or any required field is unavailable or malformed, clients
  MUST conservatively include that cache entry within INV-03's scope.
  Older clients see an ordinary family hint. Rust deduplicates keys and
  widens to the family above 32 distinct collection keys per path.

### Single-flight mutations

A client can offer query inputs with a mutation. The server MAY return
successful query data in the same response.

```json
{"input":1,"refresh":[{"path":["todos","list"],"input":false}],"maxReads":1,"timeoutMs":75}
```

```json
{"type":"ok","data":null,"invalidations":[{"path":["todos","list"]}],"refreshed":[{"index":0,"data":[]}]}
```

- **SFM-01** The client opts in by sending `refresh`. Each ordinary offer has a
  segmented path (INV-02) and an explicit `input`. SFM-06 defines an optional
  named offer for a server-assigned input. Credentials stay in HTTP
  headers. Only a mutation with `refresh` MAY include `maxReads` (maximum
  matching reads to attempt) and `timeoutMs` (total optional read time in
  milliseconds after the write). Both are optional unsigned 64-bit JSON
  integers. Omission leaves the server limit in force. Zero disables reads.
  Invalid framing gives `400 BadInput` before dispatch.
  The array, optional integers and their field markers (`,"refresh":`,
  `,"maxReads":`, `,"timeoutMs":`) together MUST fit in 8192 UTF-8 bytes.
  Excess data gives `413 PayloadTooLarge`. All other bytes count against
  IN-05. A server with SFM disabled MUST ignore well-formed offers within
  this allowance. Inspect only the first 32 offers. Skip invalid entries
  and preserve their positions. The TS client's `maxCandidates` limits
  what it offers locally and never appears on the wire.
- **SFM-02** Run reads only after a successful mutation passes RES-02, its
  response including hints fits LIM-02, and mutation permits and supervision
  have ended. Both procedures MUST opt in. Require an INV-02 match on all
  path segments and, for exact hints, the JSON input. For INV-04 require
  a positive match on every projected field on both server and client.
  Never use uncertain cache matches for inline data. Object member order
  has no effect. Missing members and explicit nulls differ. Skip ambiguous
  inputs and use only the first index of identical offers.
- **SFM-03** Each read MUST be a query with a fresh context. Require every
  declared query header key, including optional keys, to be declared by the
  mutation. Parse the query's headers from this request and run the query's
  middleware, input checks and limits. Axum extracts once per request and
  clones the root context before mutation middleware runs. Each read gets
  its own clone of that snapshot. Skip reads if cloning fails. After matching, deduplication and eligibility checks, attempt
  reads in offer order up to the smaller of the endpoint limit and the
  client's `maxReads`. Apply the shorter of the server deadline and
  `timeoutMs` to the whole read phase. Axum defaults to 32 matches, two
  reads concurrently per mutation, 64 shared slots per endpoint and 100 ms
  total after the write. Configure these with `Endpoint::single_flight`.
  Skip work when full or shutting down. Disconnect cancels the reads.
- **SFM-04** Keep every hint. Only an `ok` mutation MAY carry `refreshed`.
  Each item contains the zero-based offer `index` and successful query
  `data`, which can be null. Order has no meaning. Omit empty arrays.
  Use `Cache-Control: private, no-store` when including reads. Additional
  bytes including framing MUST fit both the configured optional response
  limit (Axum default 256 KiB) and the space left under LIM-02. A failed,
  denied, cancelled or oversized read MUST NOT change the mutation outcome
  or remove other successful reads.
- **SFM-05** Results belong only to the original reply. Never replay a
  write or resume its reads. Ignore malformed, duplicate, out-of-range or
  unhinted results. Cache adapters MUST apply data only to the same unchanged
  entry and identity. On conflicting writes or intervening cache updates,
  discard the result. The TanStack adapter tracks overlapping writes unless
  generated metadata explicitly identifies a non-invalidating mutation.
  Always honor received hints even if metadata is stale. Apply INV-03 to
  every match that did not receive data.
- **SFM-06** The optional `createdDetail` extension uses one existing slot.
  Only a client explicitly requesting a declared mutation-to-query mapping
  sends `{"path":["todos","get"],"from":"createdDetail"}` in `refresh`.
  No `input` or extra fields are allowed. Older servers skip this offer.
  Consider only the first well-formed named offer within SFM-01. Its path
  MUST match the registered target. After SFM-02 success, derive the query
  input from the public mutation data using the server mapping. Skip on
  conversion failure, ambiguity, more than 8192 UTF-8 bytes of derived JSON,
  or absence of an **exact** emitted hint for that path and input. A family
  hint never suffices. Apply ordinary deduplication in offer order and all
  SFM-03 admission checks. Only this slot includes the resolved `input`,
  for example `{"index":0,"input":7,"data":{"id":7,"done":false}}`.
  Charge the full slot to SFM-04. The client MUST verify this input against
  the exact hint for the offered path and expose it with the value to the
  imperative caller. Do not populate a cache entry from this slot.

## 6. Subscription responses (SSE)

- **SSE-01** After ORD-01 steps 1 to 8, the server awaits subscription
  middleware and resolver setup (LIM-01). If setup fails, send JSON (RES-03).
  On success, commit `200` with `Content-Type: text/event-stream` and
  `X-Accel-Buffering: no` before polling the first item. Use
  `Cache-Control: no-cache, no-transform`, or `private, no-store, no-transform`
  when setting a cookie. Once open, the status stays `200`.
- **SSE-02** Each frame is `data: <envelope>\n\n`, with the JSON envelope on
  one line. The server MUST NOT send `event:`, `id:`, or `retry:` fields. The
  envelope `type` field is the only field that identifies the frame type.
- **SSE-03** A stream contains zero or more `ok` frames, then one terminal
  frame. The terminal frame is `done`, `error`, `middleware_error`, or
  `failure`.
- **SSE-04** The server sends `done` when the procedure stream ends normally.
- **SSE-05** The first domain error or middleware error is terminal. The server
  sends the `error` or `middleware_error` frame and drops the procedure. The
  server MUST NOT send `done` after it. This includes an error from the first item.
- **SSE-06** A panic, a serialization failure, a middleware error with status
  `>= 500`, an oversized frame (LIM-02), or any other non-domain error after
  the stream starts is terminal. The server sends a `failure` frame with code
  `Internal` and drops the procedure. If the server starts graceful shutdown
  (LIM-04), the server sends a terminal `failure` frame with code `Unavailable`
  and drops the procedure. The server MUST NOT send `done` after a `failure`
  frame. Only `Internal` and `Unavailable` can occur in a stream.
- **SSE-07** After the server sends the terminal frame, it closes the response
  body and sends no more bytes.
- **SSE-08** If a response body ends with no terminal frame, the stream is
  incomplete. An incomplete stream is not a normal completion.
- **SSE-09** The default keepalive interval is 15 seconds. You can change this
  interval. After opening SSE, the server sends a keepalive after each idle
  interval using the comment `: keepalive\n\n`. Comments have no effect on the stream state.

## 7. Order of checks

- **ORD-01** The server runs these checks in order and sends the first failure:

  | Step | Check                                  | Failure                                     |
  | ---- | -------------------------------------- | ------------------------------------------- |
  | 1    | Path matches a key (HTTP-01)           | `404 NotFound`                              |
  | 2    | Method permitted for the kind          | `405 MethodNotAllowed`                      |
  | 3    | `POST` content type (IN-03)            | `415 UnsupportedMediaType`                  |
  | 4    | `POST` body size (IN-05)               | `413 PayloadTooLarge`                       |
  | 5    | Input is one JSON value (IN-02, IN-06) | `400 BadInput`                              |
  | 6    | Context headers valid (CTX-03)  | `400`–`499 ContextHeader` or `500 Internal` |
  | 7    | Context build succeeds                 | `500 Internal`                              |
  | 8    | Input deserializes (IN-07)             | `400 BadInput`                              |
  | 9    | Execute procedure or set up stream     | RES-01 to RES-03 or Sec. 6                   |

- **ORD-02** Steps 1 to 5 MUST NOT run any application code. Step 6 runs only
  pure context header parsers and runs before mutation concurrency limits and
  the context function.
- **ORD-03** A panic in application code or a context header parser MUST NOT
  close the connection with no response and MUST NOT stop the server. The
  server changes the panic into `Internal` (RES-01 or SSE-06).

## 8. Context header

- **CTX-01** A procedure MAY declare zero or more context headers. Each context
  header has a unique key within the procedure, a lowercase RFC 9110 header
  name, and a required flag. Across a router, keys and header names map 1:1.
  The router build MUST reject invalid keys, invalid or uppercase header names,
  and reserved header names (`cookie`, `set-cookie`, `content-type`, `accept`,
  Fetch forbidden headers, `proxy-*`, `sec-*`).
- **CTX-02** Context header travels only in HTTP request headers. The server
  MUST NOT read context header from query parameters, JSON bodies, or cookies.
- **CTX-03** At ORD-01 step 6, the server inspects each declared context
  header:
  - If the header appears more than once or contains bytes outside RFC 9110
    section 5.5 field-value syntax, the server sends `400 ContextHeader`.
  - If a required header is absent, the server sends `401 ContextHeader`.
  - If an optional header is absent, the procedure receives `None`.
  - If an optional header is present, the server parses it. A parse failure
    sends `ContextHeader` and MUST NOT degrade to `None`.
- **CTX-04** A context header parser error with status `400`–`499` sends a
  `failure` envelope with code `ContextHeader` and that HTTP status. Status
  values below `400` become `400`. Status values `>= 500` and caught panics
  become `500 Internal` (ENV-06). Error messages MUST NOT echo the raw header
  value.
- **CTX-05** For every non-SSE response of a procedure that declares context
  headers, the server MUST set `Cache-Control: private, no-store` and, on
  `GET`, include every declared context header name in `Vary`. Active
  SSE responses follow SSE-01.
- **CTX-06** A client MUST resolve transport headers and all non-null context
  header values concurrently (`Promise.all`) once per HTTP request, passing the call's
  `AbortSignal` to each `value({ signal })` callback. The client MUST strip
  every header name declared in `contextHeaders` from static and per-call
  `headers` before applying per-call context headers. Each inline query
  checks authorization again with the received values. A follow-up HTTP
  fetch resolves its providers again.
- **CTX-07** If a context header `value()` callback throws or rejects on a
  unary call, the client rethrows that error unchanged (or the abort reason if
  aborted). If `value()` resolves to a non-string or empty string, the client
  rejects locally with `ContextHeader` (status `0`) without sending an HTTP
  request and without including the value in the error message. A middleware
  rejection during subscription setup uses its HTTP status (RES-03). A later
  `middleware_error` frame retains the open stream's status `200` (SSE-01). Clients SHOULD inspect
  `kind === "middleware"` and the typed error payload.

## 9. Cancellation, limits, and shutdown

- **CANCEL-01** By default, when the client closes the connection before the
  response ends, the server drops the procedure. A server MAY configure
  mutations (at the endpoint, router, or procedure level) to run to completion
  after the client disconnects (supervised mutations).
- **CANCEL-02** The server detects a closed connection no later than its next
  write. As a result, the server drops an open idle subscription within one
  keepalive interval.
- **CANCEL-03** The HTTP profile has no cancel message. To cancel a call, the
  client closes the connection.
- **LIM-01** A server MAY enforce a unary execution timeout (at the endpoint,
  router, or procedure level). More specific settings override outer defaults.
  If a query or a mutation does not finish before the timeout, the server drops
  the procedure and sends `504` with code `Timeout`.
  Subscription setup has a separate finite, cooperative deadline (default
  15 seconds, configurable). It starts before context construction (ORD-01
  step 7) and ends when setup succeeds. On expiry, drop pending setup and
  send `504 Timeout`. This deadline never applies to stream items.
- **LIM-02** A server MAY enforce a maximum serialized byte size for unary
  responses and SSE event payloads (default 8 MiB, configurable at the
  endpoint, router, or procedure level). If a serialized envelope is larger
  than the limit, the server drops the procedure and sends `500 Internal`
  (RES-01) or a terminal `Internal` frame (SSE-06).
- **LIM-03** A server MAY limit the count of concurrent mutations (at the
  endpoint, router, or procedure level). If the count reaches the limit, the
  server does not execute the mutation and sends `503` with code `Unavailable`.
- **LIM-04** During graceful shutdown, the server rejects new calls and pending
  subscription setups with `503 Unavailable`. It ends active SSE subscriptions
  with a terminal `Unavailable` frame (SSE-06) and drops them. It waits for
  in-flight supervised mutations to finish before shutdown completes.

## 10. Client rules

- **CLIENT-01** Queries use `GET` by default and MAY use `POST`. Mutations use
  `POST`. Subscriptions use `GET` or `POST`. On `GET`, if the input is `null`
  or `undefined`, the client does not include the `input` parameter. If not,
  the URL ends with `?input=` + `encodeURIComponent(JSON.stringify(input))`. On
  `POST`, the client sends `Content-Type: application/json` and the body
  `{"input":…}` (IN-04), serializing the value with
  `JSON.stringify(input ?? null)`. Mutations can include SFM-01 offers.
- **CLIENT-02** Subscriptions MUST use `fetch` and read the response
  `ReadableStream` through an SSE parser (`eventsource-parser`). The client
  MUST NOT use `EventSource`.
- **CLIENT-03** If the response `Content-Type` is `text/event-stream`, the
  client reads SSE frames (Section 6). If not, the client reads the full body
  as one envelope. A subscription request can get either format (RES-03). If a
  query or a mutation gets `text/event-stream`, the client cancels the body and
  reports a `transport` error.
- **CLIENT-04** An `ok` envelope is a successful result. Every other result is
  an `RspcError` with a `kind` field:

  | `kind`       | Case                                                                                                                        | Fields                       |
  | ------------ | --------------------------------------------------------------------------------------------------------------------------- | ---------------------------- |
  | `domain`     | `error` envelope                                                                                                            | `error`, `status`            |
  | `middleware` | `middleware_error` envelope                                                                                                 | `error`, `status`            |
  | `framework`  | `failure` envelope (or client-side `ContextHeader` validation failure per CTX-07)                                           | `code`, `message`, `status`  |
  | `transport`  | `fetch` rejects; body or frame is not a correct envelope; unknown `type`; `done` outside a stream; incomplete stream (SSE-08) | `cause`, `status` (if known) |

- **CLIENT-05** The envelope determines the error kind. The client records the
  HTTP status in `status`. The client does not use `status` to determine the
  error kind. If a body is not a correct envelope, the client produces a
  `transport` error. One example is an HTML error page from a proxy.
- **CLIENT-06** A `failure` envelope with a `code` outside ENV-04 is a
  `framework` error. The client keeps the same `code` value.
- **CLIENT-07** The client passes the caller `AbortSignal` to `fetch`. When the
  signal aborts, the client MUST NOT create an `RspcError`. A query or a
  mutation rejects with the exact abort value from `fetch` or the body read. A
  subscription sends no more callbacks.
- **CLIENT-08** The client cancels the body reader if a subscription aborts,
  unsubscribes, gets a terminal frame, or gets a transport error. This closes
  the connection (CANCEL-01). The client disregards any bytes after a terminal
  frame.
- **CLIENT-09** The client disregards SSE comments and the `event`, `id`, and
  `retry` fields.
- **CLIENT-10** The raw client MUST NOT retry or reconnect. A caller such as a
  UI hook MAY open a new subscription after a disconnect. Each attempt is
  independent and MUST resolve its request metadata again. No event replay
  or deduplication is implied.
- **CLIENT-11** The client MUST be safe during server-side rendering. It keeps
  no module-level mutable state and reads or changes no globals at import time.
  It MUST NOT use `window`, `document`, or `EventSource`. The caller can give a
  custom `fetch` function. By default, the client reads `globalThis.fetch` on
  each call.

## 11. Non-goals in version 3

Version 3 excludes the following features.

- **NG-01** WebSockets.
- **NG-02** Compatibility with the pre-v3 Tauri channel format.
- **NG-03** Independent batch or multiplex requests. SFM reads depend on one write.
- **NG-04** `Last-Event-ID`, resumable streams, and automatic reconnect in the raw transport.
- **NG-05** Multipart requests and file uploads.
- **NG-06** Compatibility with the `rspc-legacy` JSON-RPC protocol.
- **NG-07** Stream results from queries or mutations (RES-02).
- **NG-08** Application-controlled HTTP status, early `flush` and changes after response commitment. RES-04 covers staged headers and cookies.
- **NG-09** CORS. Applications put a CORS layer before the transport. That
  layer sends responses to preflight `OPTIONS` requests before HTTP-04 applies.

## 12. Examples

```text
GET /rspc/users.get?input=%7B%22id%22%3A1%7D
200  application/json
{"type":"ok","data":{"id":1,"name":"Ada"}}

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
```
