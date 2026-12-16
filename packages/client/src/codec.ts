import {
	RspcDomainError,
	type RspcError,
	RspcMiddlewareError,
	RspcTransportError,
} from "./error";
import { reportCallbackError } from "./protocol";
import type {
	inferProcedureMiddlewareError,
	Procedure,
	Procedures,
	SubscriptionOptions,
	Transport,
	Unsubscribable,
} from "./types";

type Json =
	| null
	| boolean
	| number
	| string
	| readonly Json[]
	| { readonly [key: string]: Json | undefined };

/** A pure conversion to JSON and a checked conversion from untrusted JSON. */
export type WireCodec<T, Wire extends Json = Json> = {
	encode: (value: T) => Wire;
	decode: (wire: unknown) => T;
};

type Decoder<T> = Pick<WireCodec<T>, "decode">;

export type ProcedureCodec<P extends Procedure> = {
	input?: Pick<WireCodec<P["input"]>, "encode"> & Partial<Decoder<P["input"]>>;
	output?: Decoder<P["output"]>;
	error?: Decoder<P["error"]>;
	middlewareError?: Decoder<inferProcedureMiddlewareError<P>>;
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

type Codec = ProcedureCodec<Procedure> | undefined;

export function codecAt(tree: unknown, path: readonly string[]): Codec {
	for (const segment of path) {
		if (!tree || !Object.hasOwn(tree, segment)) return;
		tree = Reflect.get(tree as object, segment);
	}
	return tree as Codec;
}

export function decode(codec: Decoder<unknown> | undefined, data: unknown) {
	if (!codec) return data;
	try {
		return codec.decode(data);
	} catch (cause) {
		throw new RspcTransportError("Invalid rspc wire value", { cause });
	}
}

type Failure = RspcError<unknown, unknown>;

export function decodeError(codec: Codec, error: Failure): Failure {
	try {
		if (codec?.error && error instanceof RspcDomainError)
			return new RspcDomainError(codec.error.decode(error.error), error.status);
		if (codec?.middlewareError && error instanceof RspcMiddlewareError)
			return new RspcMiddlewareError(
				codec.middlewareError.decode(error.error),
				error.status,
			);
		return error;
	} catch (cause) {
		return new RspcTransportError("Invalid rspc error payload", { cause });
	}
}

type StreamOptions = SubscriptionOptions<unknown, unknown, unknown>;

export function subscribe(
	transport: Transport,
	path: readonly string[],
	input: unknown,
	opts: StreamOptions | undefined,
	codec: Codec,
): Unsubscribable {
	if (!codec) return transport.subscription(path, input, opts);
	let failed = false;
	let sub: Unsubscribable | undefined;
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

export function failedSubscription(
	opts: StreamOptions | undefined,
	cause: unknown,
) {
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
