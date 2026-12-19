import {
  RspcDomainError,
  type RspcError,
  RspcFrameworkError,
  RspcMiddlewareError,
  RspcTransportError,
} from "./error";
import type {
  ChangeEvent,
  HeadersRecord,
  InfiniteRefreshPage,
  Invalidation,
  MutationResult,
  QueryFreshness,
  QueryResult,
  RefreshedEntry,
  RefreshRequest,
} from "./types";

export const WILDCARD_TAG = "*";

/** Hierarchical tag prefix matching mirroring Rust `rspc_procedure::tag_matches`. */
export function tagMatches(a: string, b: string): boolean {
  if (a === WILDCARD_TAG || b === WILDCARD_TAG || a === b) return true;
  return a.length < b.length
    ? b.startsWith(a) && b.charCodeAt(a.length) === 47
    : a.startsWith(b) && a.charCodeAt(b.length) === 47;
}

/** True when any tag in `queryTags` hierarchically matches any tag in `mutationTags`. */
export function tagsHit(queryTags: readonly string[], mutationTags: readonly string[]): boolean {
  return queryTags.some((q) => mutationTags.some((m) => tagMatches(q, m)));
}

export function isEventStream(headers: Headers): boolean {
  const ct = headers.get("content-type");
  return ct ? ct.split(";", 1)[0]?.trim().toLowerCase() === "text/event-stream" : false;
}

export function splitBaseUrl(url: string): { path: string; query: string } {
  const hashIndex = url.indexOf("#");
  const withoutFragment = hashIndex === -1 ? url : url.slice(0, hashIndex);
  const queryIndex = withoutFragment.indexOf("?");
  const path = queryIndex === -1 ? withoutFragment : withoutFragment.slice(0, queryIndex);
  const query = queryIndex === -1 ? "" : withoutFragment.slice(queryIndex + 1);
  return { path: path.replace(/\/+$/, ""), query };
}

export function applyHeadersRecord(
  target: Headers,
  source: HeadersRecord,
  overrideExisting = false,
): void {
  if (Array.isArray(source)) {
    if (overrideExisting) {
      for (const [key] of source) target.delete(key);
    }
    for (const [key, value] of source) target.append(key, value);
  } else if ("forEach" in source && typeof source.forEach === "function") {
    (
      source as {
        forEach(callbackfn: (value: string, key: string) => void): void;
      }
    ).forEach((value, key) => {
      target.set(key, value);
    });
  } else {
    for (const [key, value] of Object.entries(source)) target.set(key, value);
  }
}
export type Success = {
  type: "ok";
  data?: unknown;
  unchanged?: boolean | undefined;
  invalidations?: unknown;
  refreshed?: unknown;
  fresh?: unknown;
  change?: unknown;
};
export type UnaryEnvelope = Success | RspcError<unknown, unknown>;
export type ParsedEnvelope = UnaryEnvelope | { type: "done" };

/** Decode a parsed protocol v3 envelope from any transport. */
export function decodeEnvelope(
  parsed: unknown,
  status: number,
  inStream: false,
  allowUnchanged?: boolean,
): UnaryEnvelope;
export function decodeEnvelope(
  parsed: unknown,
  status: number,
  inStream: true,
  allowUnchanged?: boolean,
): ParsedEnvelope;
export function decodeEnvelope(
  parsed: unknown,
  status: number,
  inStream: boolean,
  allowUnchanged?: boolean,
): ParsedEnvelope;
export function decodeEnvelope(
  parsed: unknown,
  status: number,
  inStream: boolean,
  allowUnchanged = false,
): ParsedEnvelope {
  if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
    return new RspcTransportError("rspc response is not an envelope object", {
      status,
    });
  }

  const record = parsed as Record<string, unknown>;
  switch (record.type) {
    case "ok": {
      const hasData = Object.hasOwn(record, "data");
      const unchanged = record.unchanged === true;
      if (unchanged && !allowUnchanged) {
        return new RspcTransportError(
          'rspc unexpected "unchanged" response on non-conditional call',
          { status },
        );
      }
      if (!hasData && !unchanged) {
        return new RspcTransportError('rspc "ok" envelope is missing "data" field', { status });
      }
      return {
        type: "ok",
        ...(hasData ? { data: record.data } : {}),
        ...(unchanged ? { unchanged: true } : {}),
        invalidations: record.invalidations,
        refreshed: record.refreshed,
        fresh: record.fresh,
        change: record.change,
      };
    }

    case "error":
    case "middleware_error": {
      if (!Object.hasOwn(record, "error")) {
        return new RspcTransportError(`rspc "${record.type}" envelope is missing "error" field`, {
          status,
        });
      }
      const change = parseChangeEvent(record.change);
      return record.type === "error"
        ? new RspcDomainError(record.error, status, change)
        : new RspcMiddlewareError(record.error, status, change);
    }

    case "failure": {
      if (typeof record.code !== "string" || typeof record.message !== "string") {
        return new RspcTransportError(
          'rspc "failure" envelope requires string "code" and "message"',
          { status },
        );
      }
      return new RspcFrameworkError(
        record.code,
        record.message,
        status,
        parseChangeEvent(record.change),
      );
    }

    case "done":
      if (!inStream) {
        return new RspcTransportError('rspc "done" envelope is only valid inside a stream', {
          status,
        });
      }
      return { type: "done" };

    default:
      return new RspcTransportError("rspc envelope has unknown type", {
        status,
      });
  }
}

function isInvalidation(hint: unknown): hint is Invalidation {
  if (!hint || typeof hint !== "object" || !("path" in hint)) return false;
  const { path } = hint;
  return (
    Array.isArray(path) &&
    path.length > 0 &&
    path.every((segment) => typeof segment === "string" && segment.length > 0)
  );
}

// Compare parsed JSON without depending on object member order.
export function equalJson(a: unknown, b: unknown): boolean {
  if (a === b) return true;
  if (
    !a ||
    !b ||
    typeof a !== "object" ||
    typeof b !== "object" ||
    Array.isArray(a) !== Array.isArray(b)
  )
    return false;
  const keys = Object.keys(a);
  return (
    keys.length === Object.keys(b).length &&
    keys.every((k) => Object.hasOwn(b, k) && equalJson(Reflect.get(a, k), Reflect.get(b, k)))
  );
}

export function parseQueryFreshness(raw: unknown): QueryFreshness | undefined {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return undefined;
  const rec = raw as Record<string, unknown>;
  if (typeof rec.etag !== "string" || rec.etag.length === 0) return undefined;
  const tags = Array.isArray(rec.tags)
    ? rec.tags.filter((t): t is string => typeof t === "string" && t.length > 0)
    : [];
  return {
    ...(typeof rec.scope === "string" ? { scope: rec.scope } : {}),
    ...(typeof rec.rev === "string" ? { rev: rec.rev } : {}),
    tags,
    etag: rec.etag,
    ...(typeof rec.maxAgeMs === "number" && Number.isFinite(rec.maxAgeMs)
      ? { maxAgeMs: rec.maxAgeMs }
      : {}),
  };
}

export function parseChangeEvent(raw: unknown): ChangeEvent | undefined {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return undefined;
  const rec = raw as Record<string, unknown>;
  const tags = Array.isArray(rec.tags)
    ? rec.tags.filter((t): t is string => typeof t === "string" && t.length > 0)
    : [];
  const evict = Array.isArray(rec.evict)
    ? rec.evict.filter((t): t is string => typeof t === "string" && t.length > 0)
    : [];
  if (tags.length === 0 && evict.length === 0) return undefined;
  return {
    ...(typeof rec.scope === "string" ? { scope: rec.scope } : {}),
    ...(typeof rec.from === "string" ? { from: rec.from } : {}),
    ...(typeof rec.rev === "string" ? { rev: rec.rev } : {}),
    tags,
    evict,
  };
}

export function queryResult(envelope: Success): QueryResult {
  const fresh = parseQueryFreshness(envelope.fresh);
  if (envelope.unchanged) {
    return {
      unchanged: true,
      ...(fresh ? { fresh } : {}),
    };
  }
  return {
    data: envelope.data,
    ...(fresh ? { fresh } : {}),
  };
}

function parseInfinitePages(raw: unknown): readonly InfiniteRefreshPage[] | undefined {
  if (!Array.isArray(raw) || raw.length === 0) return undefined;
  const pages: InfiniteRefreshPage[] = [];
  for (const item of raw) {
    if (!item || typeof item !== "object" || Array.isArray(item)) return undefined;
    const rec = item as Record<string, unknown>;
    if (typeof rec.etag !== "string" || rec.etag.length === 0) return undefined;
    if (rec.unchanged === true) {
      pages.push({ unchanged: true, etag: rec.etag });
    } else if (Object.hasOwn(rec, "data")) {
      pages.push({ data: rec.data, etag: rec.etag });
    } else {
      return undefined;
    }
  }
  return pages;
}

export type Offer = RefreshRequest & { slots: number[] };

const textEncoder = new TextEncoder();

function isBoundedResultScalar(value: unknown): boolean {
  if (typeof value === "string") {
    return value.length <= 256 && textEncoder.encode(value).byteLength <= 256;
  }
  return typeof value === "number" && Number.isSafeInteger(value) && !Object.is(value, -0);
}

type ParsedSlot =
  | {
      data?: unknown;
      unchanged?: boolean;
      fresh?: QueryFreshness;
      pages?: readonly InfiniteRefreshPage[];
      input?: unknown;
    }
  | "invalid";

type OfferDecision = "evict" | "refresh" | "ignore";

function classifyOffer(
  offer: Offer,
  invalidations: readonly Invalidation[],
  change: ChangeEvent | undefined,
  slotFresh: QueryFreshness | undefined,
): OfferDecision {
  // A result offer is explicit. An evicting write revokes access, so none is accepted.
  if (offer.from) return change?.evict.length ? "ignore" : "refresh";
  // Eviction ALWAYS dominates both explicit invalidation hints and freshness write tags.
  if (change !== undefined && change.evict.length > 0) {
    if (
      (offer.tags !== undefined && tagsHit(offer.tags, change.evict)) ||
      (slotFresh !== undefined && tagsHit(slotFresh.tags, change.evict))
    ) {
      return "evict";
    }
  }
  const matchedByHint = invalidations.some(
    (h) =>
      equalJson(h.path, offer.path) &&
      (!Object.hasOwn(h, "input") || equalJson(h.input, offer.input)),
  );
  if (matchedByHint) {
    return "refresh";
  }
  if (change !== undefined && change.tags.length > 0) {
    if (
      (offer.tags !== undefined && tagsHit(offer.tags, change.tags)) ||
      (slotFresh !== undefined && tagsHit(slotFresh.tags, change.tags))
    ) {
      return "refresh";
    }
  }
  return "ignore";
}

export function mutationResult(envelope: Success, offers?: Offer[]): MutationResult {
  const hints = envelope.invalidations;
  const invalidations = Array.isArray(hints) ? hints.filter(isInvalidation) : [];
  if (hints !== undefined && (!Array.isArray(hints) || invalidations.length !== hints.length)) {
    reportCallbackError(new RspcTransportError("invalid rspc invalidation hints"));
  }
  const change = parseChangeEvent(envelope.change);
  const refreshed: RefreshedEntry[] = [];
  if (offers?.length && Array.isArray(envelope.refreshed)) {
    const results = new Map<number, ParsedSlot>();
    for (const entry of envelope.refreshed) {
      const index = entry?.index;
      if (!Number.isInteger(index) || index < 0 || index >= offers.length) continue;
      // A repeated index invalidates every copy, even if one lacked data.
      if (results.has(index)) {
        results.set(index, "invalid");
        continue;
      }
      const fresh = parseQueryFreshness(entry.fresh);
      const pages = parseInfinitePages(entry.pages);
      if (offers[index]?.from) {
        // Keyed by the echoed input alone: it must be the bounded scalar, with whole data.
        const { input, data } = entry;
        results.set(
          index,
          isBoundedResultScalar(input) &&
            Object.hasOwn(entry, "data") &&
            data !== undefined &&
            !pages &&
            entry.unchanged !== true
            ? { data, input, ...(fresh ? { fresh } : {}) }
            : "invalid",
        );
      } else if (pages) {
        results.set(index, { pages, ...(fresh ? { fresh } : {}) });
      } else if (entry.unchanged === true) {
        results.set(index, { unchanged: true, ...(fresh ? { fresh } : {}) });
      } else if (Object.hasOwn(entry, "data") && entry.data !== undefined) {
        results.set(index, { data: entry.data, ...(fresh ? { fresh } : {}) });
      } else {
        results.set(index, "invalid");
      }
    }
    for (const [index, parsed] of results) {
      const offer = offers[index];
      if (!offer || parsed === "invalid") continue;
      if (classifyOffer(offer, invalidations, change, parsed.fresh) !== "refresh") continue;
      for (const slot of offer.slots) {
        refreshed.push({ index: slot, ...parsed });
      }
    }
  }
  return {
    data: envelope.data,
    invalidations,
    refreshed,
    ...(change ? { change } : {}),
  };
}

/**
 * Reports an error thrown by a user callback. Prefers `globalThis.reportError`;
 * when it is missing (for example in Node SSR) it logs with `console.error`
 * instead of rethrowing, which would crash the process.
 */
export function reportCallbackError(err: unknown): void {
  try {
    const host = globalThis as { reportError?: (error: unknown) => void };
    if (typeof host.reportError === "function") host.reportError(err);
    else console.error("rspc: callback threw an error", err);
  } catch {
    // A broken reporter must never reject a confirmed write or a stream callback.
  }
}
