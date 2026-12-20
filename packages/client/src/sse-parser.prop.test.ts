import { describe, expect, it } from "vitest";

import {
  createSseParser,
  EVENT_ID_RE,
  MAX_EVENT_ID_BYTES,
  type SseEvent,
  type SseParseStep,
  sseSlices,
} from "./sse-parser";

type Rng = () => number;

function mulberry32(seed: number): Rng {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = Math.imul(a ^ (a >>> 15), 1 | a);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

const int = (rng: Rng, n: number) => Math.floor(rng() * n);
const pick = <T>(rng: Rng, xs: readonly T[]): T => xs[int(rng, xs.length)];
const chance = (rng: Rng, p: number) => rng() < p;

const EOLS = ["\n", "\r\n", "\r"] as const;
const ID_CHARS = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789._~:+/=-";
const PAYLOADS = [
  '{"type":"ok","data":"hello"}',
  '{"type":"ok","data":"héllo 🚀 日本語"}',
  '{"rev":"42","tags":["t:1"]}',
  "plain:colon:value",
  "",
  " leading-space",
  "\uFEFFinner-bom",
] as const;

const validId = (rng: Rng, max = 24) =>
  Array.from({ length: 1 + int(rng, max) }, () => ID_CHARS[int(rng, ID_CHARS.length)]).join("");

/** Independent whole-stream reference oracle (no incremental chunk state). */
function oracle(wire: string, opts: { maxBufferSize: number; strictId: boolean }): SseParseStep[] {
  const out: SseParseStep[] = [];
  const text = wire.startsWith("\uFEFF") ? wire.slice(1) : wire;
  const lines: string[] = [];
  let pos = 0;
  while (pos < text.length) {
    let end = pos;
    while (end < text.length && text[end] !== "\n" && text[end] !== "\r") end++;
    if (end === text.length) break;
    lines.push(text.slice(pos, end));
    pos = text[end] === "\r" && text[end + 1] === "\n" ? end + 2 : end + 1;
  }
  const trailing = text.slice(pos);

  let data: string | undefined;
  let id: string | undefined;
  let event: string | undefined;
  const size = () => (data?.length ?? 0) + (id?.length ?? 0) + (event?.length ?? 0);

  for (const line of lines) {
    if (line === "") {
      if (data !== undefined) out.push({ type: "event", event: { data, id, event } });
      else if (id !== undefined && opts.strictId)
        return [...out, { type: "error", code: "id_without_data" }];
      data = id = event = undefined;
      continue;
    }
    if (size() + line.length > opts.maxBufferSize)
      return [...out, { type: "error", code: "buffer_exceeded" }];
    if (line.startsWith(":")) continue;
    const colon = line.indexOf(":");
    const field = colon < 0 ? line : line.slice(0, colon);
    const val = colon < 0 ? "" : line.slice(colon + (line[colon + 1] === " " ? 2 : 1));
    if (field === "data") data = data === undefined ? val : `${data}\n${val}`;
    else if (field === "event") event = val || undefined;
    else if (field === "id") {
      if (opts.strictId && (id !== undefined || !EVENT_ID_RE.test(val))) {
        return [...out, { type: "error", code: "invalid_id" }];
      }
      if (!val.includes("\0")) id = val;
    }
  }
  if (size() + trailing.length > opts.maxBufferSize)
    return [...out, { type: "error", code: "buffer_exceeded" }];
  if (
    opts.strictId &&
    trailing.startsWith("id:") &&
    trailing.length >
      (trailing.charCodeAt(3) === 32 ? MAX_EVENT_ID_BYTES + 4 : MAX_EVENT_ID_BYTES + 3)
  ) {
    return [...out, { type: "error", code: "invalid_id" }];
  }
  return out;
}

function genBlock(rng: Rng, allowEvent: boolean): string {
  const eol = () => pick(rng, EOLS);
  let out = "";
  if (chance(rng, 0.35)) out += `:${pick(rng, ["", " keepalive", ":double", " 🚀"])}${eol()}`;
  if (chance(rng, 0.25)) out += `retry:${pick(rng, [" 1000", "bad", ""])}${eol()}`;
  if (chance(rng, 0.2)) out += `${pick(rng, ["unknown: foo", "barefield", "x-meta:1"])}${eol()}`;
  if (allowEvent && chance(rng, 0.45))
    out += `event:${chance(rng, 0.7) ? " " : ""}${pick(rng, ["change", "ready", "resync", ""])}${eol()}`;
  if (chance(rng, 0.55)) {
    const id = chance(rng, 0.05) ? "k".repeat(MAX_EVENT_ID_BYTES) : validId(rng);
    out += `id:${chance(rng, 0.7) ? " " : ""}${id}${eol()}`;
  }
  for (let i = 0, n = 1 + int(rng, 3); i < n; i++) {
    out += chance(rng, 0.15)
      ? `data${eol()}`
      : `data:${chance(rng, 0.75) ? " " : ""}${pick(rng, PAYLOADS)}${eol()}`;
  }
  return out + eol();
}

function splitChunks(wire: string, rng: Rng): string[] {
  const mode = int(rng, 5);
  if (mode === 0) return [wire];
  if (mode === 1) return Array.from(wire);
  const chunks: string[] = [];
  for (let i = 0; i < wire.length;) {
    if (chance(rng, 0.15)) chunks.push("");
    const crlf = mode === 2 ? wire.indexOf("\r\n", i) : -1;
    const step =
      crlf >= i && crlf - i < 8
        ? crlf - i + 1
        : 1 + int(rng, mode === 4 ? Math.max(2, Math.min(64, wire.length - i + 1)) : 5);
    chunks.push(wire.slice(i, i + step));
    i += step;
  }
  if (chance(rng, 0.2)) chunks.push("");
  return chunks;
}

function runIncremental(
  chunks: readonly string[],
  opts: { maxBufferSize: number; strictId: boolean },
) {
  const parser = createSseParser(opts);
  const steps: SseParseStep[] = [];
  let errored = false;
  for (const chunk of chunks) {
    const emitted = parser.feed(chunk);
    expect(parser.bufferedSize()).toBeLessThanOrEqual(opts.maxBufferSize);
    for (const step of emitted) {
      expect(errored).toBe(false);
      steps.push(step);
      if (step.type === "error") {
        errored = true;
        expect(parser.bufferedSize()).toBe(0);
      } else if (opts.strictId && step.event.id !== undefined) {
        expect(EVENT_ID_RE.test(step.event.id)).toBe(true);
      }
    }
  }
  if (errored) {
    expect(parser.feed('id: 1\ndata: {"type":"ok","data":"leak"}\n\n')).toEqual([]);
    expect(parser.bufferedSize()).toBe(0);
  }
  parser.reset();
  expect(parser.bufferedSize()).toBe(0);
  expect(parser.feed("id: ok\ndata: reset\n\n")).toEqual([
    { type: "event", event: { data: "reset", id: "ok", event: undefined } },
  ]);
  return steps;
}

function shrinkChunks(chunks: string[], fails: (c: string[]) => boolean): string[] {
  let best = chunks;
  for (let pass = 0; pass < 4; pass++) {
    for (let i = best.length - 1; i >= 0 && best.length > 1; i--) {
      const next = best.toSpliced(i, 1);
      if (fails(next)) best = next;
    }
    for (let i = 0; i < best.length - 1; i++) {
      const next = [...best.slice(0, i), best[i] + best[i + 1], ...best.slice(i + 2)];
      if (fails(next)) {
        best = next;
        i--;
      }
    }
  }
  return best;
}

const FAULTS = [
  "nul_in_id",
  "valid_then_nul_id",
  "duplicate_id",
  "empty_id",
  "illegal_char_id",
  "oversized_id_terminated",
  "oversized_id_unterminated",
  "id_only_block",
  "single_chunk_oversized_data",
  "multi_line_oversized_data",
  "oversized_comment_or_event",
  "truncated_eof",
] as const;

type Fault = (typeof FAULTS)[number];

function makeFault(fault: Fault, rng: Rng, maxBuf: number) {
  const e = pick(rng, EOLS);
  const tail = `data: x${e}${e}`;
  switch (fault) {
    case "nul_in_id":
      return { payload: `id: a\0b${e}${tail}` };
    case "valid_then_nul_id":
      return { payload: `id: good${e}id: bad\0nul${e}${tail}` };
    case "duplicate_id":
      return { payload: `id: first${e}id: second${e}${tail}` };
    case "empty_id":
      return { payload: `${pick(rng, ["id:", "id: ", "id"])}${e}${tail}` };
    case "illegal_char_id":
      return {
        payload: `id: ${pick(rng, [" 1", "1 ", "a b", "a,b", "a;b", "a\tb", "é", "a\x07b"])}${e}${tail}`,
      };
    case "oversized_id_terminated":
      return { payload: `id: ${"a".repeat(MAX_EVENT_ID_BYTES + 1 + int(rng, 16))}${e}${tail}` };
    case "oversized_id_unterminated":
      return {
        payload: `id:${chance(rng, 0.5) ? " " : ""}${"b".repeat(MAX_EVENT_ID_BYTES + 1 + int(rng, 32))}`,
        eof: true,
      };
    case "id_only_block":
      return { payload: `id: ${validId(rng)}${e}${e}` };
    case "single_chunk_oversized_data":
      return { payload: `data: ${"x".repeat(maxBuf + 1 + int(rng, 64))}${e}${e}`, single: true };
    case "multi_line_oversized_data":
      return {
        payload: `data: ${"y".repeat(Math.max(8, Math.floor(maxBuf / 4)))}${e}`.repeat(6) + e,
      };
    case "oversized_comment_or_event":
      return {
        payload: `${chance(rng, 0.5) ? ": " : "event: "}${"z".repeat(maxBuf + 1 + int(rng, 32))}${e}${tail}`,
        single: chance(rng, 0.5),
      };
    case "truncated_eof":
      return { payload: `id: partial${e}data: incomplete`, eof: true };
  }
}

describe("Sans-I/O SSE parser property-based & fault-injection tests", () => {
  it("matches the reference SSE oracle across 600 randomized chunked streams", () => {
    const rng = mulberry32(0x5eed_cafe);
    const seen = new Set<string>();
    for (let trial = 0; trial < 600; trial++) {
      const opts = { maxBufferSize: pick(rng, [64, 256, 2048, 8192]), strictId: trial % 2 === 0 };
      const bom = chance(rng, 0.25) ? "\uFEFF" : "";
      let wire = bom;
      for (let b = 0, n = int(rng, 7); b < n; b++) wire += genBlock(rng, !opts.strictId);
      if (chance(rng, 0.25)) {
        wire += "data: trailing-without-eof";
        seen.add("trailing");
      }
      if (bom) seen.add("bom");
      if (wire.includes("\r\n")) seen.add("crlf");
      if (wire.includes("\r") && !wire.includes("\r\n")) seen.add("cr");

      const chunks = splitChunks(wire, rng);
      if (chunks.includes("")) seen.add("empty-chunk");

      const expected = oracle(wire, opts);
      try {
        expect(runIncremental(chunks, opts)).toEqual(expected);
      } catch (err) {
        const min = shrinkChunks(chunks, (c) => {
          try {
            expect(runIncremental(c, opts)).toEqual(oracle(c.join(""), opts));
            return false;
          } catch {
            return true;
          }
        });
        throw new Error(`trial=${trial} opts=${JSON.stringify(opts)} min=${JSON.stringify(min)}`, {
          cause: err,
        });
      }
    }
    expect([...seen].toSorted()).toEqual(["bom", "cr", "crlf", "empty-chunk", "trailing"]);
  });

  it("enforces prefix preservation, zero post-fault leaks, and bounded memory across 480 fault-injected trials", () => {
    const rng = mulberry32(0xfa01_7123);
    const hits = new Set<string>();
    for (let trial = 0; trial < 480; trial++) {
      const fault = FAULTS[trial % FAULTS.length];
      const strictId = Math.floor(trial / FAULTS.length) % 2 === 0;
      const isBuf = fault.includes("oversized_") && !fault.startsWith("oversized_id");
      const maxBufferSize = isBuf ? pick(rng, [48, 96, 160]) : 4096;

      const prefixCount = int(rng, 4);
      let prefix = "";
      for (let i = 0; i < prefixCount; i++) {
        const e = pick(rng, EOLS);
        prefix += `id: p${i}${e}data: prefix-${i}${e}${e}`;
      }
      const suffix = "id: after\ndata: post-fault-leak\n\n";
      const { payload, single, eof } = makeFault(fault, rng, maxBufferSize);
      const wire = eof ? prefix + payload : prefix + payload + suffix;
      const chunks = single
        ? [...splitChunks(prefix, rng), payload, ...splitChunks(suffix, rng)]
        : splitChunks(wire, rng);

      const opts = { maxBufferSize, strictId };
      const actual = runIncremental(chunks, opts);
      expect(actual, `trial=${trial} fault=${fault} strictId=${strictId}`).toEqual(
        oracle(wire, opts),
      );

      const prefixEvents = actual
        .slice(0, prefixCount)
        .filter((s): s is { type: "event"; event: SseEvent } => s.type === "event");
      expect(prefixEvents.map((s) => s.event.data)).toEqual(
        Array.from({ length: prefixCount }, (_, i) => `prefix-${i}`),
      );

      const errStep = actual.find((s) => s.type === "error");
      const leaked = actual.some((s) => s.type === "event" && s.event.data === "post-fault-leak");
      if (isBuf) {
        expect(errStep).toEqual({ type: "error", code: "buffer_exceeded" });
        expect(leaked).toBe(false);
      } else if (fault === "truncated_eof") {
        expect(errStep).toBeUndefined();
        expect(actual).toHaveLength(prefixCount);
      } else if (strictId) {
        expect(errStep).toEqual({
          type: "error",
          code: fault === "id_only_block" ? "id_without_data" : "invalid_id",
        });
        expect(leaked).toBe(false);
      } else {
        expect(errStep).toBeUndefined();
        for (const s of actual)
          if (s.type === "event" && s.event.id) expect(s.event.id).not.toContain("\0");
      }
      hits.add(`${fault}:${strictId}`);
    }
    expect(hits.size).toBe(FAULTS.length * 2);
  });

  it("preserves exact bytes, <=16 KiB slices, <=1 event per slice, and UTF-8 across 200 sseSlices trials", () => {
    const rng = mulberry32(0xb7e5_11ce);
    const enc = new TextEncoder();
    for (let trial = 0; trial < 200; trial++) {
      let wire = chance(rng, 0.3) ? "\uFEFF" : "";
      if (trial % 25 === 0) wire += `id: big\ndata: ${"🚀".repeat(4200)}\n\n`;
      for (let b = 0, n = 1 + int(rng, 5); b < n; b++) wire += genBlock(rng, false);

      const raw = enc.encode(wire);
      const decoder = new TextDecoder("utf-8", { fatal: true });
      const parser = createSseParser({ maxBufferSize: 64 * 1024, strictId: true });
      const actual: SseParseStep[] = [];
      const bytes: number[] = [];

      for (let off = 0; off < raw.length;) {
        const size = trial % 3 === 0 ? 1 + int(rng, 3) : 1 + int(rng, 512);
        const pkt = raw.subarray(off, Math.min(raw.length, off + size));
        off += size;
        for (const slice of sseSlices(pkt)) {
          expect(slice!.length).toBeGreaterThan(0);
          expect(slice!.length).toBeLessThanOrEqual(16 * 1024);
          for (let j = 0; j < slice!.length - 1; j++)
            expect(slice![j] !== 10 && slice![j] !== 13).toBe(true);
          for (const b of slice!) bytes.push(b);
          const steps = parser.feed(decoder.decode(slice, { stream: true }));
          expect(steps.filter((s) => s.type === "event").length).toBeLessThanOrEqual(1);
          actual.push(...steps);
        }
      }
      for (const slice of sseSlices(undefined))
        actual.push(...parser.feed(decoder.decode(slice, { stream: false })));
      expect(new Uint8Array(bytes)).toEqual(raw);
      expect(actual).toEqual(oracle(wire, { maxBufferSize: 64 * 1024, strictId: true }));
    }
  });
});
