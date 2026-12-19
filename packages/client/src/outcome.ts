import { isRspcError, type RspcError, RspcFrameworkError, RspcTransportError } from "./error";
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
  constructor(
    readonly mutation: Transport["mutation"],
    readonly mode: "outcome" | "adapter" = "outcome",
  ) {}

  phase: "local" | "custom" | "provider" | "transport" | "cancelled" | "protocol" | "response" =
    "local";
  answered = false;

  failed(cause: unknown, signal?: AbortSignal): WriteOutcome<never, unknown, unknown> {
    const write = this.phase === "local" || this.phase === "provider" ? "rejected" : "unknown";
    if (this.phase === "cancelled" || (signal?.aborted && Object.is(cause, signal.reason)))
      return { write, failure: { kind: "cancelled", cause } };
    if (this.phase === "local" && cause instanceof RspcTransportError && "cause" in cause)
      return { write, failure: { kind: "local", cause: cause.cause } };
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
