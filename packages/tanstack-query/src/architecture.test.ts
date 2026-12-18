import { readdirSync, readFileSync, statSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { describe, expect, it } from "vitest";

/**
 * Permanent zero-dependency static architecture & protocol traceability guardrails.
 * Prevents whole classes of bugs from re-entering `freshness-machine.ts`, model checkers,
 * and `PROTOCOL.md` (compatible with TypeScript 7 `tsgo` with zero compiler-API dependency).
 */

const HERE = dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = resolve(HERE, "../../..");
const MACHINE_PATH = join(HERE, "freshness-machine.ts");
const MODEL_TEST_PATH = join(HERE, "freshness.model.test.ts");
const PROTOCOL_PATH = join(REPO_ROOT, "PROTOCOL.md");

/** Strip comments while preserving newlines & string literals for sound structural checks. */
function stripComments(src: string): string {
  let out = "";
  let i = 0;
  while (i < src.length) {
    const ch = src[i];
    const next = src[i + 1];
    if (ch === "/" && next === "/") {
      while (i < src.length && src[i] !== "\n") i++;
      continue;
    }
    if (ch === "/" && next === "*") {
      i += 2;
      while (i < src.length && !(src[i] === "*" && src[i + 1] === "/")) {
        if (src[i] === "\n") out += "\n";
        i++;
      }
      i += 2;
      continue;
    }
    if (ch === '"' || ch === "'" || ch === "`") {
      const quote = ch;
      out += ch;
      i++;
      while (i < src.length) {
        const c = src[i];
        out += c;
        i++;
        if (c === "\\" && i < src.length) {
          out += src[i];
          i++;
        } else if (c === quote) {
          break;
        }
      }
      continue;
    }
    out += ch;
    i++;
  }
  return out;
}

/** Extract the brace-balanced body starting at `{` (index `openIdx`), returning end index inclusive. */
function findMatchingBrace(src: string, openIdx: number): number {
  let depth = 0;
  let i = openIdx;
  while (i < src.length) {
    const ch = src[i];
    if (ch === '"' || ch === "'" || ch === "`") {
      const quote = ch;
      i++;
      while (i < src.length) {
        if (src[i] === "\\") i += 2;
        else if (src[i] === quote) {
          i++;
          break;
        } else i++;
      }
      continue;
    }
    if (ch === "{") depth++;
    else if (ch === "}") {
      depth--;
      if (depth === 0) return i;
    }
    i++;
  }
  return src.length - 1;
}

function lineOf(src: string, idx: number): number {
  let line = 1;
  for (let i = 0; i < idx && i < src.length; i++) {
    if (src[i] === "\n") line++;
  }
  return line;
}

function collectTestFiles(dir: string, out: string[] = []): string[] {
  for (const entry of readdirSync(dir)) {
    if (
      entry === "node_modules" ||
      entry === "target" ||
      entry === "dist" ||
      entry.startsWith(".")
    ) {
      continue;
    }
    const full = join(dir, entry);
    const st = statSync(full);
    if (st.isDirectory()) {
      collectTestFiles(full, out);
    } else if (/\.test\.tsx?$/.test(entry) || (full.includes("/tests/") && entry.endsWith(".rs"))) {
      out.push(full);
    }
  }
  return out;
}

describe("freshness architecture & protocol invariants", () => {
  const machineSrc = stripComments(readFileSync(MACHINE_PATH, "utf8"));

  it("enforces exhaustive assertNever on every switch in freshness-machine.ts", () => {
    const missing: number[] = [];
    const switchRe = /\bswitch\s*\([^)]*\)\s*\{/g;
    for (const m of machineSrc.matchAll(switchRe)) {
      const openIdx = m.index + m[0].length - 1;
      const closeIdx = findMatchingBrace(machineSrc, openIdx);
      const body = machineSrc.slice(openIdx, closeIdx + 1);
      if (!/\bdefault\s*:[\s\S]*assertNever\(/.test(body)) {
        missing.push(lineOf(machineSrc, m.index));
      }
    }
    expect(
      missing,
      `Non-exhaustive switch statements without assertNever in freshness-machine.ts at lines: ${missing.join(", ")}`,
    ).toEqual([]);
  });

  it("forbids optional (?) properties on ScopeEvent union variants so guard fields can never be silently omitted", () => {
    const start = machineSrc.indexOf("export type ScopeEvent =");
    expect(start).toBeGreaterThan(-1);
    const end = machineSrc.indexOf("};", start);
    expect(end).toBeGreaterThan(start);
    const body = machineSrc.slice(start, end + 2);
    expect(body).toContain('"query-response"');
    expect(body).toContain('"change"');
    const optionalProps = [...body.matchAll(/\breadonly\s+(\w+)\?\s*:/g)].map((m) => m[1]);
    expect(
      optionalProps,
      `ScopeEvent has optional (?) guard properties: ${optionalProps.join(", ")} — use explicit "| undefined" instead`,
    ).toEqual([]);
  });

  it("forbids constructing ScopePhase attached/unattached objects outside attachScope/unattachScope (EpochProof authority)", () => {
    const findMatchingParen = (src: string, openIdx: number): number => {
      let depth = 0;
      for (let i = openIdx; i < src.length; i++) {
        if (src[i] === "(") depth++;
        else if (src[i] === ")") {
          depth--;
          if (depth === 0) return i;
        }
      }
      return src.length - 1;
    };
    const findFnSpan = (name: string): [number, number] => {
      const re = new RegExp(`function\\s+${name}\\s*\\(`);
      const m = re.exec(machineSrc);
      expect(m, `Missing authoritative helper function ${name}`).not.toBeNull();
      const parenClose = findMatchingParen(machineSrc, m!.index + m![0].length - 1);
      let i = parenClose + 1;
      let angleDepth = 0;
      while (i < machineSrc.length) {
        if (machineSrc[i] === "<") angleDepth++;
        else if (machineSrc[i] === ">") angleDepth = Math.max(0, angleDepth - 1);
        else if (machineSrc[i] === "{" && angleDepth === 0) break;
        i++;
      }
      return [i, findMatchingBrace(machineSrc, i)];
    };
    const [attachStart, attachEnd] = findFnSpan("attachScope");
    const [unattachStart, unattachEnd] = findFnSpan("unattachScope");
    const scopePhaseIdx = machineSrc.indexOf("export type ScopePhase =");
    expect(scopePhaseIdx).toBeGreaterThan(-1);
    const scopePhaseEnd = machineSrc.indexOf("};", scopePhaseIdx) + 2;

    const violations: string[] = [];
    for (const m of machineSrc.matchAll(/\bkind\s*:\s*"(attached|unattached)"/g)) {
      const idx = m.index;
      const kind = m[1];
      if (idx >= scopePhaseIdx && idx <= scopePhaseEnd) continue;
      const before = machineSrc.slice(Math.max(0, idx - 32), idx);
      if (before.includes("Extract<ScopePhase")) continue;
      if (kind === "attached" && (idx < attachStart || idx > attachEnd)) {
        violations.push(`attached literal at line ${lineOf(machineSrc, idx)}`);
      }
      if (kind === "unattached" && (idx < unattachStart || idx > unattachEnd)) {
        violations.push(`unattached literal at line ${lineOf(machineSrc, idx)}`);
      }
    }
    expect(
      violations,
      `Unguarded ScopePhase literals bypass admitEpoch / EpochProof: ${violations.join("; ")}`,
    ).toEqual([]);
  });

  it("forbids silent BFS truncation caps in freshness.model.test.ts", () => {
    const src = readFileSync(MODEL_TEST_PATH, "utf8");
    expect(src).toContain("function runExhaustiveBfs");
    expect(src).toContain("throw new Error(");
    expect(src).not.toMatch(/visited\.size\s*</);
  });

  it("traces every FRESH-XX requirement in PROTOCOL.md to at least one Rust or TS test", () => {
    const protocol = readFileSync(PROTOCOL_PATH, "utf8");
    const ruleIds = [
      ...new Set([...protocol.matchAll(/\*\*(FRESH-\d+)\*\*/g)].map((m) => m[1])),
    ].toSorted();
    expect(ruleIds.length).toBeGreaterThanOrEqual(11);

    const testContents = collectTestFiles(REPO_ROOT)
      .filter((f) => !f.endsWith("architecture.test.ts"))
      .map((f) => readFileSync(f, "utf8"))
      .join("\n");

    const uncovered = ruleIds.filter((id) => !testContents.includes(id));
    expect(
      uncovered,
      `PROTOCOL.md rules without any test reference: ${uncovered.join(", ")}`,
    ).toEqual([]);
  });

  it("keeps @rspc/client root entry free of SSE and eventsource-parser imports", () => {
    const clientSrcDir = resolve(REPO_ROOT, "packages/client/src");
    const unaryFiles = [
      "index.ts",
      "http.ts",
      "http-kit.ts",
      "revision.ts",
      "codec.ts",
      "error.ts",
      "bindings.ts",
      "manifest.ts",
      "stream.ts",
      "types.ts",
    ];
    const violations: string[] = [];
    for (const file of unaryFiles) {
      const src = stripComments(readFileSync(join(clientSrcDir, file), "utf8"));
      if (/from\s+["']eventsource-parser["']|from\s+["']\.\/sse["']/.test(src)) {
        violations.push(file);
      }
    }
    expect(
      violations,
      `Unary client files must never import SSE: ${violations.join(", ")}`,
    ).toEqual([]);
  });

  it("keeps @rspc/tanstack-query plain, react, and solid entries free of static freshness/SSE imports", () => {
    const plainFiles = [
      "index.ts",
      "engine.ts",
      "keys.ts",
      "subscription.ts",
      "react.ts",
      "solid.ts",
    ];
    const violations: string[] = [];
    for (const file of plainFiles) {
      const src = stripComments(readFileSync(join(HERE, file), "utf8"));
      if (
        /from\s+["']\.\/(invalidation|freshness-machine|freshness)["']|from\s+["']@rspc\/client\/sse["']/.test(
          src,
        )
      ) {
        violations.push(file);
      }
    }
    expect(
      violations,
      `Plain/React/Solid entrypoints must never statically import freshness or SSE: ${violations.join(", ")}`,
    ).toEqual([]);
  });
});
