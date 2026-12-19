import { RspcTransportError } from "./error";
import {
  buildRequestUrl,
  createHttpKit,
  HeaderResolutionError,
  type HttpCapability,
  parseEnvelope,
  postEnvelope,
  resolveHeadersAndContextOrAbort,
  throwIfAborted,
} from "./http-kit";
import { attemptKey, type TrackedOptions, type WriteAttempt } from "./outcome";
import {
  equalJson,
  isEventStream,
  mutationResult,
  type Offer,
  queryResult,
  type Success,
} from "./protocol";
import type {
  CallOptions,
  FreshQueryOptions,
  HttpTransportOptions,
  MutationCallOptions,
  SingleFlightOptions,
  Transport,
} from "./types";

export type { HttpCapability, HttpKit } from "./http-kit";

/** Validate read budgets before dispatch. A zero budget turns off all offers. */
export function singleFlightEnabled(options: SingleFlightOptions): boolean {
  let enabled = true;
  for (const key of ["maxCandidates", "maxReads", "timeoutMs"] as const) {
    const value = options[key];
    if (value === 0) enabled = false;
    if (value !== undefined && (!Number.isSafeInteger(value) || value < 0))
      throw new RangeError(`${key} must be a non-negative safe integer`);
  }
  const maxInf = options.maxInfinitePages;
  if (maxInf !== undefined && (!Number.isSafeInteger(maxInf) || maxInf < 0))
    throw new RangeError("maxInfinitePages must be a non-negative safe integer");
  return enabled;
}

function prepareOffers(
  body: string,
  options: MutationCallOptions | undefined,
  maxBytes: number | undefined,
) {
  if (!options?.refresh?.length || !singleFlightEnabled(options)) return;
  const { refresh, maxReads, maxCandidates = 32, timeoutMs } = options;
  const encoder = new TextEncoder();
  const available = maxBytes === undefined ? 8192 : maxBytes - encoder.encode(body).length;
  const limit =
    (maxReads === undefined ? "" : `,"maxReads":${maxReads}`) +
    (timeoutMs === undefined ? "" : `,"timeoutMs":${timeoutMs}`);
  const count = Math.min(32, maxCandidates);
  const offers: Offer[] = [];
  const items: string[] = [];
  let remaining = Math.min(8192, available) - ',"refresh":[]'.length - limit.length;
  if (!(remaining > 0)) return;
  refresh.forEach(({ path, input, from, etag, tags, pages, etags }, slot) => {
    try {
      // A result offer names its source instead of an input, and carries nothing else.
      const raw = JSON.stringify(from ?? input ?? null);
      if (raw === undefined || raw.length > 8192) return;
      const value: unknown = JSON.parse(raw);
      const same = offers.find(
        (o) =>
          equalJson(o.path, path) &&
          !o.from === !from &&
          equalJson(o.from ?? o.input, value) &&
          o.pages === pages,
      );
      if (same) {
        same.slots.push(slot);
        return;
      }
      if (offers.length >= count) return;
      let item = `{"path":${JSON.stringify(path)},"${from ? "from" : "input"}":${raw}`;
      if (etag) item += `,"etag":${JSON.stringify(etag)}`;
      if (tags?.length) item += `,"tags":${JSON.stringify(tags)}`;
      if (pages !== undefined && pages > 0) item += `,"pages":${pages}`;
      if (etags?.length) item += `,"etags":${JSON.stringify(etags)}`;
      item += "}";
      const bytes = encoder.encode(item).length + (items.length ? 1 : 0);
      if (bytes > remaining) return;
      remaining -= bytes;
      items.push(item);
      offers.push({
        path,
        ...(from ? { from: value as string[] } : { input: value }),
        ...(etag ? { etag } : {}),
        ...(tags?.length ? { tags } : {}),
        ...(pages !== undefined ? { pages } : {}),
        ...(etags?.length ? { etags } : {}),
        slots: [slot],
      });
    } catch {
      // Optional, unserializable inputs cannot fail the write.
    }
  });
  if (!items.length) return;
  return {
    offers,
    body: `${body.slice(0, -1)},"refresh":[${items.join(",")}]${limit}}`,
  };
}

export type HttpTransportResult<
  TSub extends HttpCapability<NonNullable<Transport["subscription"]>> | undefined = undefined,
  TFeed extends HttpCapability<NonNullable<Transport["changeFeed"]>> | undefined = undefined,
> = Transport &
  (TSub extends HttpCapability<NonNullable<Transport["subscription"]>>
    ? { subscription: NonNullable<Transport["subscription"]> }
    : unknown) &
  (TFeed extends HttpCapability<NonNullable<Transport["changeFeed"]>>
    ? { changeFeed: NonNullable<Transport["changeFeed"]> }
    : unknown);

/**
 * Stateless, SSR-safe unary HTTP transport implementing PROTOCOL.md v3.
 *
 * Opt into SSE subscriptions and live `/_changes` feeds by passing capabilities
 * from `@rspc/client/sse`:
 *
 * ```ts
 * import { createClient, httpTransport } from "@rspc/client";
 * import { subscriptions, changeFeed } from "@rspc/client/sse";
 *
 * const transport = httpTransport({
 *   url: "/rspc",
 *   subscriptions: subscriptions(),
 *   changeFeed: changeFeed(),
 * });
 * ```
 */
export function httpTransport<
  TSub extends HttpCapability<NonNullable<Transport["subscription"]>> | undefined = undefined,
  TFeed extends HttpCapability<NonNullable<Transport["changeFeed"]>> | undefined = undefined,
>(options: HttpTransportOptions<TSub, TFeed>): HttpTransportResult<TSub, TFeed> {
  const kit = createHttpKit(options);
  const defaultQueryMethod = options.queryMethod ?? "GET";

  async function executeUnary(
    path: string,
    input: unknown,
    method: "GET" | "POST",
    opts?: CallOptions | FreshQueryOptions,
    postBody?: string,
    attempt?: WriteAttempt,
    allowUnchanged = false,
  ): Promise<Success> {
    const signal = opts?.signal;
    // PROTOCOL.md CLIENT-07: already-aborted signal rejects with its abort reason immediately.
    throwIfAborted(signal);

    const url = buildRequestUrl(kit.base, path, method, input);
    const body = method === "POST" ? (postBody ?? postEnvelope(input)) : undefined;

    if (attempt) attempt.phase = "provider";
    let headers: Headers;
    try {
      headers = await resolveHeadersAndContextOrAbort(kit.headers, opts, method, signal);
      const etag = allowUnchanged && opts && "etag" in opts ? opts.etag : undefined;
      if (etag) {
        headers.set("X-Rspc-Etag", etag);
      }
    } catch (cause) {
      // PROTOCOL.md CLIENT-07: an abort during header or context resolution rejects with the exact abort value.
      throwIfAborted(signal);
      if (cause instanceof HeaderResolutionError) {
        if (attempt?.mode === "outcome") throw cause.cause;
        throw new RspcTransportError("failed to resolve request headers", {
          cause: cause.cause,
        });
      }
      // PROTOCOL.md CTX-07: rethrow context header value() errors and ContextHeader framework errors unchanged.
      throw cause;
    }
    throwIfAborted(signal);

    if (attempt) attempt.phase = "local";
    const fetchFn = kit.getFetch();
    let response: Response;
    try {
      const init: {
        method: string;
        headers: Headers;
        body?: string;
        signal?: AbortSignal;
        credentials?: typeof kit.credentials;
      } = {
        method,
        headers,
      };
      if (body !== undefined) init.body = body;
      if (signal !== undefined) init.signal = signal;
      if (kit.credentials !== undefined) {
        init.credentials = kit.credentials;
      }
      if (attempt) attempt.phase = "transport";
      response = await fetchFn(url, init);
    } catch (cause) {
      // PROTOCOL.md CLIENT-07: rethrow the exact abort value, never wrap in RspcError.
      if (signal?.aborted) {
        if (attempt) attempt.phase = "cancelled";
        throw cause;
      }
      throw new RspcTransportError("rspc request failed", { cause });
    }
    if (signal?.aborted) {
      void response.body?.cancel().catch(() => {});
      throwIfAborted(signal);
    }

    // PROTOCOL.md CLIENT-03: an SSE response on a unary call must not hang on response.text().
    if (isEventStream(response.headers)) {
      if (attempt) attempt.phase = "protocol";
      void response.body?.cancel().catch(() => {});
      throw new RspcTransportError("expected JSON envelope for unary call, got text/event-stream", {
        status: response.status,
      });
    }

    let text: string;
    try {
      text = await response.text();
    } catch (cause) {
      if (signal?.aborted) {
        if (attempt) attempt.phase = "cancelled";
        throw cause;
      }
      throw new RspcTransportError("failed to read rspc response body", {
        cause,
        status: response.status,
      });
    }
    throwIfAborted(signal);

    const envelope = parseEnvelope(text, response.status, false, allowUnchanged);
    if (envelope instanceof Error) {
      if (attempt) attempt.phase = envelope instanceof RspcTransportError ? "protocol" : "response";
      throw envelope;
    }
    return envelope;
  }

  async function mutation(path: readonly string[], input: unknown, opts?: TrackedOptions) {
    const tracker = opts?.[attemptKey];
    const attempt = tracker?.mutation === mutation ? tracker : undefined;
    if (attempt) attempt.phase = "local";
    throwIfAborted(opts?.signal);
    const baseBody = postEnvelope(input);
    const prepared = prepareOffers(baseBody, opts, options.maxRequestBytes);
    const envelope = await executeUnary(
      path.join("."),
      input,
      "POST",
      opts,
      prepared?.body ?? baseBody,
      attempt,
    );
    return mutationResult(envelope, prepared?.offers);
  }

  const transport: Transport = {
    query(path, input, opts) {
      return executeUnary(path.join("."), input, opts?.method ?? defaultQueryMethod, opts).then(
        (result) => result.data,
      );
    },
    queryFresh(path, input, opts) {
      return executeUnary(
        path.join("."),
        input,
        opts?.method ?? defaultQueryMethod,
        opts,
        undefined,
        undefined,
        true,
      ).then(queryResult);
    },
    mutation,
    ...(options.subscriptions ? { subscription: options.subscriptions(kit) } : {}),
    ...(options.changeFeed ? { changeFeed: options.changeFeed(kit) } : {}),
  };

  return transport as HttpTransportResult<TSub, TFeed>;
}
