import { badContext, type TransportContext } from "./context";
import { RspcTransportError } from "./error";
import {
  applyHeadersRecord,
  decodeEnvelope,
  type ParsedEnvelope,
  splitBaseUrl,
  type UnaryEnvelope,
} from "./protocol";
import type {
  CallOptions,
  FetchLike,
  HeadersInput,
  HeadersRecord,
  RequestCredentialsMode,
  TransportCall,
} from "./types";

export interface HttpKit {
  readonly url: string;
  readonly base: { readonly path: string; readonly query: string };
  readonly headers: HeadersInput | undefined;
  readonly fetch: FetchLike | undefined;
  readonly credentials: RequestCredentialsMode | undefined;
  getFetch(): FetchLike;
}

export type HttpCapability<T> = (kit: HttpKit) => T;

/** Internal transport marker set by `httpTransport` when `headers` is a dynamic function. */
export const dynamicHeadersKey = Symbol.for("@rspc/client.dynamicHeaders");

export class HeaderResolutionError {
  constructor(readonly cause: unknown) {}
}

export function parseEnvelope(
  rawText: string,
  status: number,
  inStream: false,
  allowUnchanged?: boolean,
): UnaryEnvelope;
export function parseEnvelope(
  rawText: string,
  status: number,
  inStream: true,
  allowUnchanged?: boolean,
): ParsedEnvelope;
export function parseEnvelope(
  rawText: string,
  status: number,
  inStream: boolean,
  allowUnchanged = false,
): ParsedEnvelope {
  let parsed: unknown;
  try {
    parsed = JSON.parse(rawText);
  } catch (cause) {
    return new RspcTransportError("rspc response is not valid JSON", {
      cause,
      status,
    });
  }

  return decodeEnvelope(parsed, status, inStream, allowUnchanged);
}

export function serializeInput(input: unknown): string | undefined {
  try {
    return JSON.stringify(input);
  } catch (cause) {
    throw new RspcTransportError("failed to serialize rspc input to JSON", {
      cause,
    });
  }
}

export function postEnvelope(input: unknown): string {
  return `{"input":${serializeInput(input ?? null) ?? "null"}}`;
}

export function buildRequestUrl(
  base: { readonly path: string; readonly query: string },
  path: string,
  method: "GET" | "POST",
  input: unknown,
): string {
  let encodedPath: string;
  try {
    encodedPath = encodeURIComponent(path);
  } catch (cause) {
    throw new RspcTransportError("failed to encode rspc procedure path", {
      cause,
    });
  }
  const endpoint = `${base.path}/${encodedPath}`;
  const url = base.query ? `${endpoint}?${base.query}` : endpoint;
  if (method === "POST" || input === null || input === undefined) return url;
  const serialized = serializeInput(input);
  if (serialized === undefined) return url;
  // Keep any query string from the configured base URL; input goes last.
  return `${url}${base.query ? "&" : "?"}input=${encodeURIComponent(serialized)}`;
}

const BEARER_PREFIX = /^bearer\s+/i;

/**
 * PROTOCOL.md Section 8: a header mapped to a `CallContext` key can only come from `withContext()`.
 * Colliding ambient headers fail even on public calls so server identity never diverges from cache keys.
 * Keys mapped as `bearer: true` are framed with `Bearer <token>` and reject double-prefixed tokens.
 */
export function setContextHeaders(
  headers: Headers,
  context: Pick<TransportContext, "keys"> | undefined,
  values: Readonly<Record<string, string>> | undefined,
): void {
  const keys = context?.keys;
  if (!keys) return;
  for (const [key, meta] of Object.entries(keys)) {
    if (meta.http !== undefined && headers.has(meta.http)) {
      throw badContext(
        `"${meta.http}" carries context "${key}"; bind it with withContext()`,
        "invalid",
        key,
      );
    }
  }
  if (!values) return;
  for (const [key, raw] of Object.entries(values)) {
    const meta = keys[key];
    if (!meta?.http) {
      throw badContext(
        `context "${key}" has no HTTP header mapping; export bindings from HttpPlan`,
        "invalid",
        key,
      );
    }
    if (meta.bearer) {
      if (BEARER_PREFIX.test(raw)) {
        throw badContext(
          `context "${key}" must be a raw token without a "Bearer " prefix`,
          "invalid",
          key,
        );
      }
      headers.set(meta.http, `Bearer ${raw}`);
    } else {
      headers.set(meta.http, raw);
    }
  }
}

async function resolveHeadersAndContext(
  transportHeaders: HeadersInput | undefined,
  callHeaders: HeadersRecord | undefined,
  context: TransportContext | undefined,
  method: "GET" | "POST",
  signal: AbortSignal | undefined,
): Promise<Headers> {
  // Resolve transport headers and all context values concurrently.
  const transportHeadersPromise: Promise<HeadersRecord | undefined> =
    typeof transportHeaders === "function"
      ? Promise.resolve()
          .then(() => transportHeaders())
          .catch((cause) => {
            throw new HeaderResolutionError(cause);
          })
      : Promise.resolve(transportHeaders);
  const [resolvedTransportHeaders, values] = await Promise.all([
    transportHeadersPromise,
    context?.resolve(signal),
  ]);

  const headers = new Headers();
  if (resolvedTransportHeaders !== undefined) {
    applyHeadersRecord(headers, resolvedTransportHeaders, false);
  }
  if (callHeaders !== undefined) {
    applyHeadersRecord(headers, callHeaders, true);
  }
  setContextHeaders(headers, context, values);

  if (method === "POST") {
    // PROTOCOL.md CLIENT-01 / IN-03: POST must carry application/json.
    headers.set("Content-Type", "application/json");
  } else {
    // Avoid unnecessary cross-origin CORS preflights on GET.
    headers.delete("content-type");
  }

  return headers;
}

export function abortReason(signal: AbortSignal): unknown {
  return signal.reason ?? new DOMException("The operation was aborted.", "AbortError");
}

export function throwIfAborted(signal: AbortSignal | undefined): void {
  if (!signal?.aborted) return;
  if (typeof signal.throwIfAborted === "function") {
    signal.throwIfAborted();
  }
  throw abortReason(signal);
}

/**
 * Reject with the exact abort reason as soon as `signal` aborts instead of waiting for a slow
 * promise to settle.
 */
export function orAbort<T>(promise: Promise<T>, signal: AbortSignal | undefined): Promise<T> {
  if (!signal) return promise;
  return new Promise<T>((resolve, reject) => {
    const onAbort = () => {
      reject(abortReason(signal));
    };
    signal.addEventListener("abort", onAbort, { once: true });
    promise.then(
      (value) => {
        signal.removeEventListener("abort", onAbort);
        resolve(value);
        return undefined;
      },
      (err) => {
        signal.removeEventListener("abort", onAbort);
        reject(err);
      },
    );
    // Attach the rejection handler above before rejecting a pre-aborted signal,
    // so abandoned promises never become unhandled rejections.
    if (signal.aborted) onAbort();
  });
}

/** Resolves headers and call context concurrently, or rejects as soon as the signal aborts. */
export function resolveHeadersAndContextOrAbort(
  transportHeaders: HeadersInput | undefined,
  opts: (Pick<CallOptions, "headers"> & TransportCall) | undefined,
  method: "GET" | "POST",
  signal: AbortSignal | undefined,
): Promise<Headers> {
  return orAbort(
    resolveHeadersAndContext(transportHeaders, opts?.headers, opts?.context, method, signal),
    signal,
  );
}

export function createHttpKit(options: {
  url: string;
  fetch?: FetchLike | undefined;
  headers?: HeadersInput | undefined;
  credentials?: RequestCredentialsMode | undefined;
}): HttpKit {
  const base = splitBaseUrl(options.url);
  return {
    url: options.url,
    base,
    headers: options.headers,
    fetch: options.fetch,
    credentials: options.credentials,
    getFetch() {
      const fn = options.fetch ?? globalThis.fetch;
      if (typeof fn !== "function") {
        throw new RspcTransportError("no fetch implementation available");
      }
      return fn;
    },
  };
}
