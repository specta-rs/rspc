import type { RouterContext } from "../src";
import { setupRustServer } from "./rust-server";

export type AuthError = { code: "Expired" } | { code: "Forbidden" };

export type ContextE2eProcedures = {
  ctx: {
    profile: {
      kind: "query";
      input: null;
      output: string;
      error: AppError;
      context: {
        auth: "secret";
        tenant?: "public";
      };
      middlewareError: AuthError;
    };
    update: {
      kind: "mutation";
      input: { name: string };
      output: string;
      error: AppError;
      context: { auth: "secret" };
      middlewareError: AuthError;
    };
    stream: {
      kind: "subscription";
      input: number;
      output: string;
      error: AppError;
      context: { auth: "secret" };
      middlewareError: AuthError;
    };
  };
};

export const e2eContext: RouterContext = {
  keys: {
    auth: { secret: true, http: "authorization", bearer: true },
    tenant: { secret: false, http: "x-tenant-id" },
  },
  procedures: [
    [["ctx", "profile"], { auth: true, tenant: false }],
    [["ctx", "update"], { auth: true }],
    [["ctx", "stream"], { auth: true }],
  ],
};

export type AppError =
  | { code: "EmptyName" }
  | { code: "MidStream"; detail: { reason: string } }
  | { code: "CursorExpired" };

type User = { id: number; name: string };
type Route<Kind, Input, Output> = {
  kind: Kind;
  input: Input;
  output: Output;
  error: AppError;
};

export type E2eProcedures = {
  whoami: Route<"query", null, string | null>;
  "space key": Route<"query", null, string>;
  panic: Route<"query", null, null>;
  missing: Route<"query", null, null>;
  users: {
    get: Route<"query", number, User>;
    list: Route<"query", number, User[]>;
    create: Route<"mutation", { name: string }, User>;
  };
  events: {
    ticks: Route<"subscription", number, number>;
    error: Route<"subscription", null, number>;
    panic: Route<"subscription", null, number>;
    idle: Route<"subscription", null, number>;
    droppedCount: Route<"query", null, number>;
    resumable: Route<"subscription", number, string> & { resumable: true };
  };
};

/** Register a fresh Axum server for the importing test suite. */
export function setupE2eServer() {
  return setupRustServer({
    packageName: "rspc-axum",
    target: "--example",
    binary: "e2e_server",
  });
}
