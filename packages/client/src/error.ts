import type { ChangeEvent } from "./types";

/** Framework failure codes defined by PROTOCOL.md ENV-04. */
export type KnownFailureCode =
  | "NotFound"
  | "MethodNotAllowed"
  | "UnsupportedMediaType"
  | "PayloadTooLarge"
  | "BadInput"
  | "BadContext"
  | "Forbidden"
  | "Internal"
  | "Timeout"
  | "Unavailable";

/**
 * Failure code returned in a `failure` envelope.
 * Preserves unknown future codes per PROTOCOL.md CLIENT-06.
 */
export type FailureCode = KnownFailureCode | (string & {});

/** Structured reason attached to `BadContext` failures. */
export type ContextErrorReason = "missing" | "invalid" | "duplicate" | "unknown" | "too_large";

const RSPC_ERROR_BRAND = Symbol.for("rspc.error");

function applicationMessage(error: unknown, fallback: string): string {
  const message =
    typeof error === "object" && error !== null && Object.hasOwn(error, "message")
      ? (error as { message: unknown }).message
      : error;
  return typeof message === "string" && message.trim() ? message : fallback;
}

abstract class RspcErrorBase extends Error {
  readonly [RSPC_ERROR_BRAND] = true as const;
  abstract readonly kind: "domain" | "middleware" | "framework" | "transport";
  /** Committed freshness change event attached when a mutation committed before failing. */
  readonly change?: ChangeEvent | undefined;

  constructor(message: string, options?: ErrorOptions, change?: ChangeEvent) {
    super(message, options);
    if (change !== undefined) this.change = change;
  }

  static [Symbol.hasInstance](value: unknown): boolean {
    return isRspcError(value);
  }
}

/**
 * Typed domain error returned by a procedure (`{"type":"error","error":E}`).
 * See PROTOCOL.md ENV-03 and CLIENT-04.
 */
export class RspcDomainError<TError = unknown> extends RspcErrorBase {
  readonly kind = "domain" as const;
  readonly error: TError;
  readonly status: number | undefined;

  override get name(): string {
    return "RspcDomainError";
  }

  constructor(error: TError, status?: number, change?: ChangeEvent) {
    super(applicationMessage(error, "rspc domain error"), undefined, change);
    this.error = error;
    this.status = status;
  }

  static override [Symbol.hasInstance](value: unknown): boolean {
    return isRspcError(value) && value.kind === "domain";
  }
}

/**
 * Typed middleware error returned by a middleware layer (`{"type":"middleware_error","error":M}`).
 * See PROTOCOL.md ENV-01, ENV-03, and CLIENT-04.
 *
 * Note: for unary HTTP calls `status` is the 400-499 HTTP status (default 422), for terminal
 * `middleware_error` frames emitted inside an open SSE subscription `status` is 200, and for
 * non-HTTP transports such as Tauri IPC `status` is `undefined`. Match on `err.kind === "middleware"`
 * and `err.error` rather than relying on `err.status`.
 */
export class RspcMiddlewareError<TMiddlewareError = unknown> extends RspcErrorBase {
  readonly kind = "middleware" as const;
  readonly error: TMiddlewareError;
  readonly status: number | undefined;

  override get name(): string {
    return "RspcMiddlewareError";
  }

  constructor(error: TMiddlewareError, status?: number, change?: ChangeEvent) {
    super(applicationMessage(error, "rspc middleware error"), undefined, change);
    this.error = error;
    this.status = status;
  }

  static override [Symbol.hasInstance](value: unknown): boolean {
    return isRspcError(value) && value.kind === "middleware";
  }
}

/**
 * Framework-level failure returned by the server (`{"type":"failure","code":C,"message":S}`)
 * or raised locally before dispatch (`status === undefined`).
 * See PROTOCOL.md ENV-04, CLIENT-04, and CLIENT-06.
 */
export class RspcFrameworkError extends RspcErrorBase {
  readonly kind = "framework" as const;
  readonly code: FailureCode;
  /** HTTP status code when received over HTTP, or `undefined` on non-HTTP transports and local rejections. */
  readonly status: number | undefined;
  /** Structured context error reason on `BadContext` failures, when available. */
  readonly reason?: ContextErrorReason | (string & {}) | undefined;
  /** Declared context key associated with a `BadContext` failure (omitted for `reason: "unknown"`). */
  readonly key?: string | undefined;

  override get name(): string {
    return "RspcFrameworkError";
  }

  constructor(
    code: FailureCode,
    message: string,
    status?: number,
    change?: ChangeEvent,
    reason?: ContextErrorReason | (string & {}),
    key?: string,
  ) {
    super(message, undefined, change);
    this.code = code;
    this.status = status;
    if (reason !== undefined) this.reason = reason;
    if (key !== undefined) this.key = key;
  }

  static override [Symbol.hasInstance](value: unknown): boolean {
    return isRspcError(value) && value.kind === "framework";
  }
}

/**
 * Transport or protocol error: network failure, invalid envelope, truncated stream, etc.
 * See PROTOCOL.md CLIENT-04, CLIENT-05, and SSE-08.
 */
export class RspcTransportError extends RspcErrorBase {
  readonly kind = "transport" as const;
  /** A subscription lost its connection. Never authorizes retrying a write. */
  readonly reconnectable: boolean;
  readonly status: number | undefined;
  declare readonly cause?: unknown;

  override get name(): string {
    return "RspcTransportError";
  }

  constructor(
    message: string,
    options?: {
      cause?: unknown;
      status?: number | undefined;
      reconnectable?: boolean;
      change?: ChangeEvent | undefined;
    },
  ) {
    super(
      message,
      options?.cause !== undefined ? { cause: options.cause } : undefined,
      options?.change,
    );
    this.status = options?.status;
    this.reconnectable = options?.reconnectable ?? false;
  }

  static override [Symbol.hasInstance](value: unknown): boolean {
    return isRspcError(value) && value.kind === "transport";
  }
}

/**
 * Discriminated union of all rspc error kinds (PROTOCOL.md CLIENT-04).
 * Narrow on `err.kind` (`"domain" | "middleware" | "framework" | "transport"`).
 *
 * When `TMiddlewareError` is `never` (the default for procedures without typed
 * middleware layers), the `"middleware"` branch collapses out of the union.
 */
export type RspcError<TError = unknown, TMiddlewareError = never> =
  | RspcDomainError<TError>
  | ([TMiddlewareError] extends [never] ? never : RspcMiddlewareError<TMiddlewareError>)
  | RspcFrameworkError
  | RspcTransportError;

/**
 * Base constructor for `instanceof RspcError` checks at runtime.
 * Works across ESM/CJS boundaries via a global brand symbol and narrows to `RspcError`.
 */
export const RspcError = RspcErrorBase as unknown as abstract new (
  ...args: never[]
) => RspcError<unknown, unknown>;

/**
 * `RspcError` thrown by a mutation adapter, stamped with write certainty:
 * `"rejected"` when the procedure guaranteed never ran, or `"unknown"` when it may have committed.
 */
export type RspcMutationError<TError = unknown, TMiddlewareError = never> = RspcError<
  TError,
  TMiddlewareError
> & {
  readonly write: "rejected" | "unknown";
};

/**
 * Type guard that narrows `unknown` to `RspcError<TError, TMiddlewareError>`.
 * Uses a global symbol brand so it works across dual ESM/CJS module graphs.
 */
export function isRspcError<TError = unknown, TMiddlewareError = unknown>(
  value: unknown,
): value is RspcError<TError, TMiddlewareError> {
  return (
    typeof value === "object" &&
    value !== null &&
    (value as Record<symbol, unknown>)[RSPC_ERROR_BRAND] === true
  );
}
