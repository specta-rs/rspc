import { RspcDomainError, type RspcError, RspcMiddlewareError, RspcTransportError } from "./error";
import { reportCallbackError } from "./protocol";
import type {
  ChangeEvent,
  inferProcedureMiddlewareError,
  Procedure,
  Procedures,
  SubscriptionOptions,
  Transport,
  Unsubscribable,
} from "./types";

/** Convert an application value to its declared wire shape and validate received data. */
export type WireCodec<T, Wire> = {
  encode: (value: T) => Wire;
  decode: (wire: Wire) => T;
};

type Decoder<Wire> = { decode: (wire: Wire) => unknown };

export type ProcedureCodec<P extends Procedure> = {
  input?: { encode: (value: never) => P["input"] };
  output?: Decoder<P["output"]>;
  error?: Decoder<P["error"]>;
  middlewareError?: Decoder<inferProcedureMiddlewareError<P>>;
};

declare const wireProcedure: unique symbol;
/** The pre-codec procedure a decoded leaf came from. Result offers work on wire values. */
export type WireOf<P> = P extends { readonly [wireProcedure]?: infer W extends Procedure } ? W : P;

/** Change only configured fields. Preserve paths, context requirements and operation kinds. */
export type DecodedProcedures<P, C> = (P extends Procedure
  ? { readonly [wireProcedure]?: P }
  : unknown) & {
  [K in keyof P]: K extends keyof C
    ? P extends Procedure
      ? K extends "input"
        ? C[K] extends { encode: (value: infer V) => unknown }
          ? V
          : P[K]
        : C[K] extends { decode: (wire: never) => infer V }
          ? V
          : P[K]
      : DecodedProcedures<P[K], C[K]>
    : P[K];
};

/** Sparse tree keyed by procedure segments, just like the generated router. */
export type ProcedureCodecs<P extends Procedures> = {
  [K in keyof P]?: P[K] extends Procedure
    ? ProcedureCodec<P[K]>
    : P[K] extends Procedures
      ? ProcedureCodecs<P[K]>
      : never;
};

const U64_MAX = 0xffff_ffff_ffff_ffffn;
/** Canonical unsigned decimal strings, including values above Number.MAX_SAFE_INTEGER. */
export const u64: WireCodec<bigint, string> = {
  encode(value) {
    if (typeof value !== "bigint" || value < 0n || value > U64_MAX)
      throw new RangeError("Expected a u64 bigint");
    return value.toString();
  },
  decode(wire) {
    if (typeof wire !== "string" || !/^(0|[1-9][0-9]{0,19})$/.test(wire))
      throw new TypeError("Expected a canonical u64 decimal string");
    const value = BigInt(wire);
    if (value > U64_MAX) throw new RangeError("u64 overflow");
    return value;
  },
};

// The dynamic proxy has already checked the procedure at the typed API boundary.
type Codec =
  | (Omit<ProcedureCodec<Procedure>, "input"> & {
      input?: { encode: (value: unknown) => unknown };
    })
  | undefined;

export function codecAt(tree: unknown, path: readonly string[]): Codec {
  for (const segment of path) {
    if (!tree || !Object.hasOwn(tree, segment)) return;
    tree = Reflect.get(tree, segment);
  }
  return tree as Codec;
}

export function decode(codec: Decoder<unknown> | undefined, data: unknown, change?: ChangeEvent) {
  if (!codec) return data;
  try {
    return codec.decode(data);
  } catch (cause) {
    throw new RspcTransportError("Invalid rspc wire value", { cause, change });
  }
}

type Failure = RspcError<unknown, unknown>;

export function decodeError(codec: Codec, error: Failure): Failure {
  try {
    if (codec?.error && error instanceof RspcDomainError)
      return new RspcDomainError(codec.error.decode(error.error), error.status, error.change);
    if (codec?.middlewareError && error instanceof RspcMiddlewareError)
      return new RspcMiddlewareError(
        codec.middlewareError.decode(error.error),
        error.status,
        error.change,
      );
    return error;
  } catch (cause) {
    return new RspcTransportError("Invalid rspc error payload", {
      cause,
      change: error.change,
    });
  }
}

type StreamOptions = SubscriptionOptions<unknown, unknown, unknown>;

const MISSING_SUBSCRIPTIONS_MSG =
  'This transport does not support subscriptions. Configure `subscriptions: subscriptions()` from "@rspc/client/sse".';

export function subscribe(
  transport: Transport,
  path: readonly string[],
  input: unknown,
  opts: StreamOptions | undefined,
  codec: Codec,
): Unsubscribable {
  if (!transport.subscription) {
    let cancelled = false;
    queueMicrotask(() => {
      if (cancelled || opts?.signal?.aborted) return;
      try {
        opts?.onError?.(new RspcTransportError(MISSING_SUBSCRIPTIONS_MSG));
      } catch (err) {
        reportCallbackError(err);
      }
    });
    return {
      unsubscribe() {
        cancelled = true;
      },
    };
  }
  if (!codec) return transport.subscription(path, input, opts);
  let failed = false;
  let sub: Unsubscribable | undefined = undefined;
  sub = transport.subscription(path, input, {
    ...opts,
    onData(data) {
      if (failed) return;
      let value: unknown;
      try {
        value = decode(codec.output, data);
      } catch (error) {
        failed = true;
        sub?.unsubscribe();
        return opts?.onError?.(error as RspcTransportError);
      }
      opts?.onData?.(value);
    },
    onError(error) {
      if (!failed) opts?.onError?.(decodeError(codec, error));
    },
    onComplete() {
      if (!failed) opts?.onComplete?.();
    },
  });
  if (failed) sub.unsubscribe();
  return {
    unsubscribe() {
      if (!failed) sub?.unsubscribe();
    },
  };
}

export function failedSubscription(opts: StreamOptions | undefined, cause: unknown) {
  let cancelled = false;
  queueMicrotask(() => {
    if (cancelled || opts?.signal?.aborted) return;
    try {
      opts?.onError?.(new RspcTransportError("Invalid rspc input", { cause }));
    } catch (err) {
      reportCallbackError(err);
    }
  });
  return {
    unsubscribe() {
      cancelled = true;
    },
  };
}
