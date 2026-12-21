import {
  isRspcError,
  RspcDomainError,
  type RspcError,
  RspcFrameworkError,
  RspcMiddlewareError,
  type RspcMutationError,
  RspcTransportError,
} from "./error";
import type { MutationCallOptions, Transport } from "./types";

/** Application failures retain their declared payloads. Local causes are opaque. */
export type WriteFailure<E = unknown, M = never> =
  | RspcError<E, M>
  | { kind: "protocol"; cause: RspcTransportError }
  | { kind: "provider"; cause: unknown }
  | { kind: "cancelled"; cause: unknown }
  | { kind: "local"; cause: unknown };

/** Acknowledgement means the procedure returned success. No failure implies rollback. */
export type WriteOutcome<Result, E = unknown, M = never> =
  | { write: "acknowledged"; result: Result }
  | { write: "rejected"; failure: WriteFailure<E, M> }
  | { write: "unknown"; failure: WriteFailure<E, M> };

// Only an actual HTTP failure envelope can establish an admission rejection.
// ORD-01, LIM-03 and LIM-04. Never infer this from status or a thrown code alone.
function admissionRejected(error: RspcFrameworkError): boolean {
  switch (error.code) {
    case "NotFound":
      return error.status === 404;
    case "MethodNotAllowed":
      return error.status === 405;
    case "UnsupportedMediaType":
      return error.status === 415;
    case "PayloadTooLarge":
      return error.status === 413;
    case "BadInput":
      return error.status === 400;
    case "ContextHeader":
      return error.status >= 400 && error.status < 500;
    case "Unavailable":
      return error.status === 503;
    default:
      return false;
  }
}

// Per invocation, including concurrent calls that throw the same object or primitive.
// Keep the transport contract and the exceptions from mutate/execute unchanged.
export const attemptKey = Symbol.for("@rspc/client.writeAttempt");
export type TrackedOptions = MutationCallOptions & {
  [attemptKey]?: WriteAttempt;
};

export class WriteAttempt {
  // A wrapper may make other calls before or after forwarding these options.
  // Only the mutation method invoked directly by the client can attest dispatch.
  constructor(readonly mutation: Transport["mutation"]) {}

  phase: "local" | "custom" | "provider" | "transport" | "cancelled" | "protocol" | "response" =
    "local";
  answered = false;
  /** The original transport `headers` failure, reported as the provider cause. */
  headerCause?: { readonly value: unknown };

  failed(
    cause: unknown,
    signal?: AbortSignal,
  ): Exclude<WriteOutcome<never, unknown, unknown>, { write: "acknowledged" }> {
    const write = this.phase === "local" || this.phase === "provider" ? "rejected" : "unknown";
    if (this.phase === "cancelled" || (signal?.aborted && Object.is(cause, signal.reason)))
      return { write, failure: { kind: "cancelled", cause } };
    if (this.phase === "local" && cause instanceof RspcTransportError && "cause" in cause)
      return { write, failure: { kind: "local", cause: cause.cause } };
    if (this.phase === "provider" && this.headerCause) cause = this.headerCause.value;
    if (this.phase === "provider" || this.phase === "local")
      return { write, failure: { kind: this.phase, cause } };
    if (this.phase === "protocol" && cause instanceof RspcTransportError)
      return { write, failure: { kind: "protocol", cause } };
    if (
      this.phase === "response" &&
      cause instanceof RspcFrameworkError &&
      !cause.change &&
      admissionRejected(cause)
    )
      return { write: "rejected", failure: cause };
    return {
      write,
      failure: isRspcError(cause)
        ? cause
        : new RspcTransportError("rspc mutation failed", { cause }),
    };
  }
}

/**
 * Construct a fresh `RspcError` instance stamped with write certainty without mutating `cause`.
 * Preserves `instanceof`, `isRspcError`, `Error.isError`, `stack`, and all error fields.
 */
export function stampMutationError<TError = unknown, TMiddlewareError = never>(
  cause: unknown,
  write: "rejected" | "unknown",
): RspcMutationError<TError, TMiddlewareError> {
  let error: RspcError<unknown, unknown>;
  if (isRspcError(cause)) {
    switch (cause.kind) {
      case "domain":
        error = new RspcDomainError(cause.error, cause.status, cause.change);
        break;
      case "middleware":
        error = new RspcMiddlewareError(cause.error, cause.status, cause.change);
        break;
      case "framework":
        error = new RspcFrameworkError(cause.code, cause.message, cause.status, cause.change);
        break;
      case "transport":
        error = new RspcTransportError(cause.message, {
          cause: cause.cause,
          status: cause.status,
          reconnectable: cause.reconnectable,
          change: cause.change,
        });
        break;
    }
    if (cause.message !== error.message) error.message = cause.message;
    if (cause.stack !== undefined) error.stack = cause.stack;
  } else {
    error = new RspcTransportError("rspc call failed locally", { cause });
  }
  return Object.assign(error, { write }) as RspcMutationError<TError, TMiddlewareError>;
}
