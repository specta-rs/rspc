/** Framework failure codes defined by PROTOCOL.md ENV-04. */
export type KnownFailureCode =
	| "NotFound"
	| "MethodNotAllowed"
	| "UnsupportedMediaType"
	| "PayloadTooLarge"
	| "BadInput"
	| "Internal"
	| "Timeout"
	| "Unavailable";

/**
 * Failure code returned in a `failure` envelope.
 * Preserves unknown future codes per PROTOCOL.md CLIENT-06.
 */
export type FailureCode = KnownFailureCode | (string & {});

const RSPC_ERROR_BRAND = Symbol.for("rspc.error");

abstract class RspcErrorBase extends Error {
	readonly [RSPC_ERROR_BRAND] = true as const;
	abstract readonly kind: "domain" | "framework" | "transport";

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
	readonly status: number;

	override get name(): string {
		return "RspcDomainError";
	}

	constructor(error: TError, status: number) {
		super("rspc domain error");
		this.error = error;
		this.status = status;
	}

	static override [Symbol.hasInstance](value: unknown): boolean {
		return isRspcError(value) && value.kind === "domain";
	}
}

/**
 * Framework-level failure returned by the server (`{"type":"failure","code":C,"message":S}`).
 * See PROTOCOL.md ENV-04, CLIENT-04, and CLIENT-06.
 */
export class RspcFrameworkError extends RspcErrorBase {
	readonly kind = "framework" as const;
	readonly code: FailureCode;
	readonly status: number;

	override get name(): string {
		return "RspcFrameworkError";
	}

	constructor(code: FailureCode, message: string, status: number) {
		super(message);
		this.code = code;
		this.status = status;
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
	readonly status: number | undefined;
	declare readonly cause?: unknown;

	override get name(): string {
		return "RspcTransportError";
	}

	constructor(
		message: string,
		options?: { cause?: unknown; status?: number | undefined },
	) {
		super(
			message,
			options?.cause !== undefined ? { cause: options.cause } : undefined,
		);
		this.status = options?.status;
	}

	static override [Symbol.hasInstance](value: unknown): boolean {
		return isRspcError(value) && value.kind === "transport";
	}
}

/**
 * Discriminated union of all rspc error kinds (PROTOCOL.md CLIENT-04).
 * Narrow on `err.kind` (`"domain" | "framework" | "transport"`).
 */
export type RspcError<TError = unknown> =
	| RspcDomainError<TError>
	| RspcFrameworkError
	| RspcTransportError;

/**
 * Base constructor for `instanceof RspcError` checks at runtime.
 * Works across ESM/CJS boundaries via a global brand symbol and narrows to `RspcError`.
 */
export const RspcError = RspcErrorBase as unknown as abstract new (
	...args: never[]
) => RspcError;

/**
 * Type guard that narrows `unknown` to `RspcError<TError>`.
 * Uses a global symbol brand so it works across dual ESM/CJS module graphs.
 */
export function isRspcError<TError = unknown>(
	value: unknown,
): value is RspcError<TError> {
	return (
		typeof value === "object" &&
		value !== null &&
		(value as Record<symbol, unknown>)[RSPC_ERROR_BRAND] === true
	);
}
