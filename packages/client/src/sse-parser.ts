/** Maximum UTF-8 byte length of a resumable subscription event ID (`PROTOCOL.md` RESUME-02). */
export const MAX_EVENT_ID_BYTES = 1024;

/** Strict wire grammar for resumable subscription event IDs (`PROTOCOL.md` RESUME-02). */
export const EVENT_ID_RE = /^[A-Za-z0-9._~:+/=-]{1,1024}$/;

const LINE_END = /\r\n?|\n/g;
const MAX_SLICE_BYTES = 16 * 1024;

export type SseEvent = { data: string; id: string | undefined; event: string | undefined };
export type SseParseErrorCode = "buffer_exceeded" | "invalid_id" | "id_without_data";
export type SseParseStep =
  | { type: "event"; event: SseEvent }
  | { type: "error"; code: SseParseErrorCode };

export interface SseParserOptions {
  /** Maximum buffered characters across the pending line and current event fields. */
  maxBufferSize: number;
  /** Enforce `PROTOCOL.md` RESUME-02/04/CLIENT-09 strict `id:` rules. */
  strictId?: boolean;
}

export interface SseParser {
  feed(chunk: string): SseParseStep[];
  bufferedSize(): number;
  reset(): void;
}

/**
 * Sans-I/O byte slicer: splits raw chunks at each CR/LF (or 16 KiB cap) so incremental SSE
 * consumers dispatch at most one event per slice and bound partial-line decoding.
 */
export function* sseSlices(bytes: Uint8Array | undefined): Generator<Uint8Array | undefined> {
  if (!bytes) {
    yield undefined; // Flush pending UTF-8 at EOF.
    return;
  }
  for (let offset = 0; offset < bytes.length;) {
    const start = offset;
    const limit = Math.min(start + MAX_SLICE_BYTES, bytes.length);
    while (offset < limit) {
      const b = bytes[offset++];
      if (b === 10 || b === 13) break;
    }
    yield bytes.subarray(start, offset);
  }
}

/**
 * Sans-I/O incremental WHATWG SSE parser (`retry` and unknown fields ignored).
 * Performs zero I/O, never throws, and fails closed on the first protocol or buffer error.
 */
export function createSseParser(opts: SseParserOptions): SseParser {
  let started = false;
  let failed = false;
  let skipLf = false;
  let pending = "";
  let data: string | undefined;
  let id: string | undefined;
  let event: string | undefined;

  const bufferedSize = () =>
    pending.length + (data?.length ?? 0) + (id?.length ?? 0) + (event?.length ?? 0);

  const reset = () => {
    started = failed = skipLf = false;
    pending = "";
    data = id = event = undefined;
  };

  const fail = (out: SseParseStep[], code: SseParseErrorCode): true => {
    failed = true;
    pending = "";
    data = id = event = undefined;
    out.push({ type: "error", code });
    return true;
  };

  const onLine = (line: string, out: SseParseStep[]): boolean => {
    if (line === "") {
      const ev = { data, id, event };
      data = id = event = undefined;
      if (ev.data !== undefined) {
        out.push({ type: "event", event: { data: ev.data, id: ev.id, event: ev.event } });
      } else if (ev.id !== undefined && opts.strictId) {
        return fail(out, "id_without_data");
      }
      return false;
    }
    // Since every field value is strictly shorter than its line, passing this check bounds all fields.
    if (bufferedSize() + line.length > opts.maxBufferSize) return fail(out, "buffer_exceeded");
    const colon = line.indexOf(":");
    if (colon === 0) return false; // comment
    const field = colon < 0 ? line : line.slice(0, colon);
    const value = colon < 0 ? "" : line.slice(colon + (line.charCodeAt(colon + 1) === 32 ? 2 : 1));
    if (field === "data") data = data === undefined ? value : `${data}\n${value}`;
    else if (field === "event") event = value || undefined;
    else if (field === "id") {
      if (opts.strictId && (id !== undefined || !EVENT_ID_RE.test(value))) {
        return fail(out, "invalid_id");
      }
      if (!value.includes("\0")) id = value;
    }
    return false;
  };

  const feed = (chunk: string): SseParseStep[] => {
    if (failed || !chunk) return [];
    const out: SseParseStep[] = [];
    let start = 0;
    if (!started) {
      started = true;
      if (chunk.charCodeAt(0) === 0xfeff) start = 1;
    } else if (skipLf && chunk.charCodeAt(0) === 10) {
      start = 1;
    }
    skipLf = start < chunk.length && chunk.endsWith("\r");
    for (;;) {
      LINE_END.lastIndex = start;
      if (!LINE_END.exec(chunk)) break;
      const end = LINE_END.lastIndex;
      const term =
        chunk.charCodeAt(end - 2) === 13 && chunk.charCodeAt(end - 1) === 10 && end - 2 >= start
          ? 2
          : 1;
      const line = pending + chunk.slice(start, end - term);
      pending = "";
      start = end;
      if (onLine(line, out)) return out;
    }
    pending += chunk.slice(start);
    if (bufferedSize() > opts.maxBufferSize) {
      fail(out, "buffer_exceeded");
    } else if (
      opts.strictId &&
      pending.startsWith("id:") &&
      pending.length >
        (pending.charCodeAt(3) === 32 ? MAX_EVENT_ID_BYTES + 4 : MAX_EVENT_ID_BYTES + 3)
    ) {
      fail(out, "invalid_id");
    }
    return out;
  };

  return { feed, bufferedSize, reset };
}
