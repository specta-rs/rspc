import { type ContextHeaderValue, isContextHeaderValue } from "./context";
import { RspcFrameworkError, RspcTransportError } from "./error";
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

/** Internal call option: context keys the procedure requires, so null/undefined values fail locally. */
export const requiredContextKey = Symbol.for("@rspc/client.requiredContext");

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

async function resolveHeadersAndContext(
  transportHeaders: HeadersInput | undefined,
  callHeaders: HeadersRecord | undefined,
  context: Record<string, ContextHeaderValue | null> | undefined,
  contextHeaders: Readonly<Record<string, string>> | undefined,
  requiredContext: ReadonlySet<string> | undefined,
  method: "GET" | "POST",
  signal: AbortSignal | undefined,
): Promise<Headers> {
  const contextEntries: {
    key: string;
    headerName: string;
    entry: ContextHeaderValue;
  }[] = [];

  if (context !== undefined) {
    for (const [key, entry] of Object.entries(context)) {
      const headerName = contextHeaders?.[key];
      if (!headerName) {
        throw new RspcFrameworkError(
          "ContextHeader",
          `missing contextHeaders mapping for context header "${key}"`,
          0,
        );
      }
      if (entry === null || entry === undefined) {
        continue;
      }
      if (!isContextHeaderValue(entry) || entry.key !== key) {
        throw new RspcFrameworkError(
          "ContextHeader",
          `invalid context header value for key "${key}"`,
          0,
        );
      }
      contextEntries.push({ key, headerName, entry });
    }
  }

  // PROTOCOL.md CTX-06: resolve transport headers and all non-null context header
  // values concurrently, passing `{ signal }` to every context value callback.
  const transportHeadersPromise: Promise<HeadersRecord | undefined> =
    typeof transportHeaders === "function"
      ? Promise.resolve()
          .then(() => transportHeaders())
          .catch((cause) => {
            throw new HeaderResolutionError(cause);
          })
      : Promise.resolve(transportHeaders);

  const contextValuePromises = contextEntries.map(async ({ key, headerName, entry }) => {
    const raw = await entry.value({ signal });
    // PROTOCOL.md CTX-07: null/undefined omits optional headers and fails locally for required ones;
    // empty strings and other non-string values always reject locally without echoing the value.
    if (raw === null || raw === undefined) {
      if (requiredContext?.has(key)) {
        throw new RspcFrameworkError(
          "ContextHeader",
          `required context header "${key}" resolved to ${String(raw)}`,
          0,
        );
      }
      return undefined;
    }
    if (typeof raw !== "string" || raw.length === 0) {
      throw new RspcFrameworkError(
        "ContextHeader",
        `context header "${key}" resolved to an empty or invalid value`,
        0,
      );
    }
    return { key, headerName, value: raw };
  });

  const [resolvedTransportHeaders, ...resolvedContextValues] = await Promise.all([
    transportHeadersPromise,
    ...contextValuePromises,
  ]);

  const headers = new Headers();

  if (resolvedTransportHeaders !== undefined) {
    applyHeadersRecord(headers, resolvedTransportHeaders, false);
  }

  if (callHeaders !== undefined) {
    applyHeadersRecord(headers, callHeaders, true);
  }

  // PROTOCOL.md CTX-06: strip all declared context headers from static and
  // per-call `headers` before applying per-call context values.
  if (contextHeaders !== undefined) {
    for (const headerName of Object.values(contextHeaders)) {
      headers.delete(headerName);
    }
  }

  for (const resolved of resolvedContextValues) {
    if (!resolved) continue;
    const { key, headerName, value } = resolved;
    try {
      headers.set(headerName, value);
    } catch {
      throw new RspcFrameworkError(
        "ContextHeader",
        `context header "${key}" resolved to an invalid HTTP header value`,
        0,
      );
    }
  }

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
 * Resolves headers and context headers concurrently, rejecting with the exact abort
 * reason as soon as the signal aborts instead of waiting for slow promises to settle.
 */
export async function resolveHeadersAndContextOrAbort(
  transportHeaders: HeadersInput | undefined,
  opts:
    | (Pick<CallOptions, "headers" | "context" | "contextHeaders"> & {
        [requiredContextKey]?: ReadonlySet<string> | undefined;
      })
    | undefined,
  method: "GET" | "POST",
  signal: AbortSignal | undefined,
): Promise<Headers> {
  const resolving = resolveHeadersAndContext(
    transportHeaders,
    opts?.headers,
    opts?.context,
    opts?.contextHeaders,
    opts?.[requiredContextKey],
    method,
    signal,
  );
  if (!signal) return resolving;

  return new Promise<Headers>((resolve, reject) => {
    const onAbort = () => {
      reject(abortReason(signal));
    };
    signal.addEventListener("abort", onAbort, { once: true });
    resolving.then(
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
