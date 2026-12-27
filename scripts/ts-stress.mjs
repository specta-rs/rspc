#!/usr/bin/env node
/**
 * Large-schema TypeScript check for bound call context.
 *
 * Generates a realistic router of 100 procedures in 10 namespaces (queries, mutations and
 * subscriptions, with no context, a required secret, a secret plus a public tenant, and an
 * optional secret, plus one key only a file route declares) and type-checks two programs
 * against the package sources:
 *
 * 1. `ok.ts` uses every procedure through `withContext` views, with the raw client and the
 *    TanStack utils. It must compile, within a budget of type instantiations over an empty
 *    program that imports the same packages. The budget is what a regression in the bound
 *    context types `B` would move first.
 * 2. `errors.ts` makes one mistake per line. Each must produce exactly one diagnostic, on
 *    that line, whose text names the thing to fix. A wall of unrelated errors fails the check.
 */

import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const DIR = mkdtempSync(resolve(ROOT, "packages/tanstack-query/node_modules/.ts-stress-"));
const TSC = resolve(ROOT, "packages/tanstack-query/node_modules/.bin/tsc");

/** Type instantiations `ok.ts` may add over the baseline program. Measured: about 94,000. */
const MAX_INSTANTIATIONS = 150_000;
/** Seconds of check time for `ok.ts`. Measured: about 0.1 on a laptop. */
const MAX_CHECK_SECONDS = 10;

const NAMESPACES = 10;
const PER_NAMESPACE = 10;
const CONTEXTS = [
  "",
  ' context: { session: "secret" };',
  ' context: { session: "secret"; tenant: "public" };',
  ' context: { session?: "secret" };',
];
const contextOf = (ns, i) => CONTEXTS[(ns + i) % CONTEXTS.length];
const kindOf = (i) => (i < 6 ? "query" : i < 9 ? "mutation" : "subscription");

function bindings() {
  let out = `import type { RouteContext } from "@rspc/client";\n\n`;
  out += `export type Row<N extends number> = { id: number; shard: N; name: string; tags: string[]; meta: { createdAt: string; owner: { id: string; role: "admin" | "member" } | null } };\n`;
  out += `export type Problem = { code: "NotFound" } | { code: "Conflict"; detail: { field: string } };\n\n`;
  out += `export type Procedures = {\n`;
  const procedures = [];
  const keys = { session: { secret: true, http: "authorization", bearer: true } };
  for (let ns = 0; ns < NAMESPACES; ns++) {
    out += `\tns${ns}: {\n`;
    for (let i = 0; i < PER_NAMESPACE; i++) {
      const kind = kindOf(i);
      const context = contextOf(ns, i);
      const input =
        kind === "query"
          ? i % 2
            ? "{ id: number }"
            : "null"
          : `{ id: number; patch: Partial<Row<${ns}>> }`;
      out += `\t\tp${i}: { kind: "${kind}"; input: ${input}; output: Row<${ns}>${kind === "query" && i % 3 === 0 ? "[]" : ""}; error: Problem;${context} };\n`;
      if (context) {
        const required = {};
        if (context.includes("session")) required.session = !context.includes("session?");
        if (context.includes("tenant")) required.tenant = true;
        procedures.push([[`ns${ns}`, `p${i}`], required]);
      }
    }
    out += `\t};\n`;
  }
  out += `} & RouteContext<{ uploadToken: "secret" }>;\n\n`;
  keys.tenant = { secret: false, http: "x-tenant" };
  keys.uploadToken = { secret: true, http: "x-upload-token" };
  out += `export const rpc = {\n\tcontractHash: "v1-stress",\n\tcontext: ${JSON.stringify({ keys, procedures })},\n} as const;\n`;
  return out;
}

const HEADER = `import { createClient, httpTransport, withContext } from "@rspc/client";
import { subscriptions } from "@rspc/client/sse";
import { createTanstackQueryUtils } from "@rspc/tanstack-query";
import { optimistic } from "@rspc/tanstack-query/optimistic";
import { type Procedures, rpc } from "./bindings";

const client = createClient<Procedures>({
  ...rpc,
  transport: httpTransport({ url: "/rspc", subscriptions: subscriptions() }),
});
const api = createTanstackQueryUtils(client, { optimistic: optimistic() });
const token = { id: "user_1", value: () => "jwt" };
`;

function okProgram() {
  let out = `${HEADER}
// One view per stage of an application: signed in, then inside a tenant.
const session = withContext(api, { session: token });
const tenant = withContext(session, { tenant: "acme" });
const rawTenant = withContext(withContext(client, { session: token }), { tenant: "acme" });
// A key that only a file route declares binds like any other.
export const uploads = withContext(tenant, { uploadToken: { id: "u", value: () => "t" } });

export const used = [\n`;
  for (let ns = 0; ns < NAMESPACES; ns++) {
    for (let i = 0; i < PER_NAMESPACE; i++) {
      const kind = kindOf(i);
      const path = `ns${ns}.p${i}`;
      const input = kind === "query" ? (i % 2 ? "{ id: 1 }" : "null") : "{ id: 1, patch: {} }";
      if (kind === "query") {
        out += `  tenant.${path}.queryOptions(${i % 2 ? `{ input: ${input} }` : ""}),\n`;
        out += `  tenant.${path}.queryKey(${i % 2 ? `{ input: ${input} }` : ""}),\n`;
        out += `  rawTenant.${path}.query(${i % 2 ? input : ""}),\n`;
      } else if (kind === "mutation") {
        // Each mutation changes a list and a detail, as those of an application do.
        out += `  tenant.${path}.mutationOptions({ optimistic: ({ input, seq }, update) => {\n`;
        out += `    update(tenant.ns${ns}.p3, (rows, { id }) => rows.map((row) => (row.id === id ? { ...row, ...input.patch } : row)));\n`;
        out += `    update(tenant.ns${ns}.p1, (row) => (seq && row.id === input.id ? { ...row, ...input.patch } : row));\n`;
        out += `  } }),\n`;
        out += `  rawTenant.${path}.mutate(${input}),\n`;
      } else {
        out += `  rawTenant.${path}.subscribe(${input}, { onData: (row) => row.shard }),\n`;
      }
    }
  }
  out += `];\n
// Outputs keep their exact types through a view.
export const shard: Promise<3> = rawTenant.ns3.p1.query({ id: 1 }).then((row) => row.shard);
// A procedure without context is callable on any view, bound or not.
export const open = [client.ns0.p0.query(), api.ns0.p0.queryOptions()];
`;
  return out;
}

/** One mistake per case, on the line marked with its index. */
const CASES = [
  {
    code: `client.ns0.p1.query({ id: 1 });`,
    expect: ["Bind this first: withContext(view, { session: ... })"],
    why: "a required key that was never bound names the key and the fix",
  },
  {
    code: `withContext(client, { session: token }).ns0.p2.query(null);`,
    expect: ["Bind this first: withContext(view, { tenant: ... })"],
    why: "a partly bound view names only the key that is still missing",
  },
  {
    code: `withContext(api, { session: token }).ns8.p6.mutationOptions();`,
    expect: ["Bind this first: withContext(view, { tenant: ... })"],
    why: "the same message deep in the router, through the TanStack utils",
  },
  {
    code: `withContext(client, { sesion: token });`,
    expect: ["sesion"],
    why: "a misspelled key is reported on the key",
  },
  {
    code: `withContext(client, { session: "raw-jwt" });`,
    expect: ["ContextProvider"],
    why: "a secret key refuses a plain string and says what it takes",
  },
  {
    code: `withContext(withContext(client, { session: token }), { tenant: "acme" }).ns9.p7.mutate({ id: "1", patch: {} });`,
    expect: ["string", "number"],
    why: "a wrong input on the 98th procedure is one error about the field",
  },
  {
    code: `withContext(client, { session: undefined as typeof token | undefined }).ns0.p1.query({ id: 1 });`,
    expect: ["Bind this first: withContext(view, { session: ... })"],
    why: "an imperative call on a view that may still be loading is refused",
  },
  {
    code: `withContext(client, { session: null, tenant: "acme" }).ns0.p1.query({ id: 1 });`,
    expect: ["Bind this first: withContext(view, { session: ... })"],
    why: "a view that is signed out for certain is refused like an unbound one",
  },
  {
    code: `withContext(api, { session: token }).ns0.p7.mutationOptions({ optimistic: (_, update) => update(api.ns0.p0, () => [1]) });`,
    expect: ["Row<0>"],
    why: "an optimistic reducer of the wrong type is reported on the row it should return",
  },
  {
    code: `const detached: (input: { id: number }) => Promise<unknown> = client.ns0.p1.query;`,
    expect: ['ContextRequired<"session">'],
    why: "an unbound method cannot be assigned to an ordinary callback type",
  },
];

function errorProgram() {
  let out = `${HEADER}\n`;
  const lines = out.split("\n").length;
  CASES.forEach((test, index) => {
    test.line = lines + index;
    out += `${test.code}\n`;
  });
  return out;
}

function tsc(file, extra = []) {
  const config = {
    extends: "../../../tsconfig.json",
    compilerOptions: {
      noEmit: true,
      emitDeclarationOnly: false,
      declaration: false,
      declarationMap: false,
      types: [],
    },
    files: [file],
  };
  const project = resolve(DIR, `tsconfig.${file}.json`);
  writeFileSync(project, JSON.stringify(config));
  const run = spawnSync(TSC, ["-p", project, "--pretty", "false", ...extra], { encoding: "utf8" });
  return { status: run.status, output: `${run.stdout}${run.stderr}` };
}
const stat = (output, name) => {
  const match = output.match(new RegExp(`${name}:\\s+([0-9.]+)`));
  if (!match) throw new Error(`tsc printed no "${name}":\n${output}`);
  return Number(match[1]);
};

writeFileSync(resolve(DIR, "bindings.ts"), bindings());
writeFileSync(resolve(DIR, "baseline.ts"), `${HEADER}export { api, token, withContext };\n`);
writeFileSync(resolve(DIR, "ok.ts"), okProgram());
writeFileSync(resolve(DIR, "errors.ts"), errorProgram());

const failures = [];
try {
  const baseline = tsc("baseline.ts", ["--extendedDiagnostics"]);
  const ok = tsc("ok.ts", ["--extendedDiagnostics"]);
  if (baseline.status !== 0) failures.push(`baseline.ts does not compile:\n${baseline.output}`);
  if (ok.status !== 0) failures.push(`ok.ts does not compile:\n${ok.output}`);
  else {
    const added = stat(ok.output, "Instantiations") - stat(baseline.output, "Instantiations");
    const types = stat(ok.output, "Types") - stat(baseline.output, "Types");
    const seconds = stat(ok.output, "Check time");
    console.log(
      `100 procedures, ${NAMESPACES} namespaces: +${added} instantiations, +${types} types, ${seconds}s check (budget ${MAX_INSTANTIATIONS} instantiations, ${MAX_CHECK_SECONDS}s)`,
    );
    if (added > MAX_INSTANTIATIONS) {
      failures.push(`ok.ts adds ${added} instantiations, over the budget of ${MAX_INSTANTIATIONS}`);
    }
    if (seconds > MAX_CHECK_SECONDS) {
      failures.push(`ok.ts takes ${seconds}s to check, over the budget of ${MAX_CHECK_SECONDS}s`);
    }
  }

  const errors = tsc("errors.ts");
  // `file(line,col): error TSxxxx: message`, followed by indented elaboration lines.
  const diagnostics = [];
  for (const line of errors.output.split("\n")) {
    const head = line.match(/^(.*)\((\d+),\d+\): error (TS\d+): (.*)$/);
    if (head) diagnostics.push({ file: head[1], line: Number(head[2]), text: head[4] });
    else if (diagnostics.length && line.startsWith(" ")) diagnostics.at(-1).text += `\n${line}`;
  }
  for (const test of CASES) {
    const hits = diagnostics.filter((d) => d.file.endsWith("errors.ts") && d.line === test.line);
    const label = `errors.ts:${test.line} (${test.why})`;
    if (hits.length !== 1) {
      failures.push(
        `${label}: expected exactly one diagnostic, got ${hits.length}\n  ${test.code}`,
      );
      continue;
    }
    const missing = test.expect.filter((text) => !hits[0].text.includes(text));
    if (missing.length) {
      failures.push(
        `${label}: the diagnostic does not mention ${JSON.stringify(missing)}:\n${hits[0].text}`,
      );
    } else {
      const shown = hits[0].text
        .split("\n")
        .slice(0, 2)
        .map((line) => line.trim());
      console.log(`ok  ${test.why}\n    ${shown.join(" ").slice(0, 160)}`);
    }
  }
  const stray = diagnostics.filter(
    (d) => !CASES.some((test) => d.file.endsWith("errors.ts") && d.line === test.line),
  );
  if (stray.length) {
    failures.push(
      `unexpected diagnostics:\n${stray.map((d) => `  ${d.file}:${d.line} ${d.text}`).join("\n")}`,
    );
  }
} finally {
  if (!process.env.RSPC_KEEP_TS_STRESS) rmSync(DIR, { recursive: true, force: true });
}

if (failures.length) {
  console.error(`\nTypeScript stress check FAILED:\n${failures.map((f) => `- ${f}`).join("\n")}`);
  process.exit(1);
}
console.log(
  "\nLarge-schema context types compile within budget and every mistake is one clear diagnostic.",
);
