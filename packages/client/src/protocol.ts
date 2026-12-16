import {
	RspcDomainError,
	type RspcError,
	RspcFrameworkError,
	RspcMiddlewareError,
	RspcTransportError,
} from "./error";
import type {
	CreatedDetailRequest,
	Invalidation,
	MutationResult,
	RefreshRequest,
} from "./types";
export type Success = {
	type: "ok";
	data: unknown;
	invalidations?: unknown;
	refreshed?: unknown;
};
export type UnaryEnvelope = Success | RspcError<unknown, unknown>;
export type ParsedEnvelope = UnaryEnvelope | { type: "done" };

/** Decode a parsed protocol v3 envelope from any transport. */
export function decodeEnvelope(
	parsed: unknown,
	status: number,
	inStream: false,
): UnaryEnvelope;
export function decodeEnvelope(
	parsed: unknown,
	status: number,
	inStream: true,
): ParsedEnvelope;
export function decodeEnvelope(
	parsed: unknown,
	status: number,
	inStream: boolean,
): ParsedEnvelope;
export function decodeEnvelope(
	parsed: unknown,
	status: number,
	inStream: boolean,
): ParsedEnvelope {
	if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
		return new RspcTransportError("rspc response is not an envelope object", {
			status,
		});
	}

	const record = parsed as Record<string, unknown>;
	switch (record.type) {
		case "ok":
			if (!Object.hasOwn(record, "data")) {
				return new RspcTransportError(
					'rspc "ok" envelope is missing "data" field',
					{ status },
				);
			}
			return {
				type: "ok",
				data: record.data,
				invalidations: record.invalidations,
				refreshed: record.refreshed,
			};

		case "error":
		case "middleware_error":
			if (!Object.hasOwn(record, "error")) {
				return new RspcTransportError(
					`rspc "${record.type}" envelope is missing "error" field`,
					{ status },
				);
			}
			return record.type === "error"
				? new RspcDomainError(record.error, status)
				: new RspcMiddlewareError(record.error, status);

		case "failure":
			if (
				typeof record.code !== "string" ||
				typeof record.message !== "string"
			) {
				return new RspcTransportError(
					'rspc "failure" envelope requires string "code" and "message"',
					{ status },
				);
			}
			return new RspcFrameworkError(record.code, record.message, status);

		case "done":
			if (!inStream) {
				return new RspcTransportError(
					'rspc "done" envelope is only valid inside a stream',
					{ status },
				);
			}
			return { type: "done" };

		default:
			return new RspcTransportError("rspc envelope has unknown type", {
				status,
			});
	}
}

function isInvalidation(hint: unknown): hint is Invalidation {
	if (!hint || typeof hint !== "object" || !("path" in hint)) return false;
	const { path } = hint;
	return (
		Array.isArray(path) &&
		path.length > 0 &&
		path.every((segment) => typeof segment === "string" && segment.length > 0)
	);
}

// Compare parsed JSON without depending on object member order.
export function equalJson(a: unknown, b: unknown): boolean {
	if (a === b) return true;
	if (
		!a ||
		!b ||
		typeof a !== "object" ||
		typeof b !== "object" ||
		Array.isArray(a) !== Array.isArray(b)
	)
		return false;
	const keys = Object.keys(a);
	return (
		keys.length === Object.keys(b).length &&
		keys.every(
			(k) =>
				Object.hasOwn(b, k) && equalJson(Reflect.get(a, k), Reflect.get(b, k)),
		)
	);
}

/** Undefined means widen cache invalidation, but decline inline refreshes. */
export function matchesCollection(
	key: unknown,
	input: unknown,
): boolean | undefined {
	if (
		!key ||
		typeof key !== "object" ||
		Array.isArray(key) ||
		!input ||
		typeof input !== "object" ||
		Array.isArray(input)
	)
		return;
	const fields = Object.entries(key);
	if (!fields.length) return;
	let matches = true;
	for (const [field, expected] of fields) {
		if (!Object.hasOwn(input, field)) return;
		const actual = Reflect.get(input, field);
		if (
			typeof actual !== typeof expected ||
			!(
				typeof expected === "string" ||
				typeof expected === "boolean" ||
				(Number.isSafeInteger(expected) && Number.isSafeInteger(actual))
			)
		)
			return;
		if (expected !== actual) matches = false;
	}
	return matches;
}

export type Offer = (RefreshRequest | CreatedDetailRequest) & {
	slots: number[];
};

export function mutationResult(
	envelope: Success,
	offers?: Offer[],
): MutationResult {
	const hints = envelope.invalidations;
	const invalidations = Array.isArray(hints)
		? hints.filter(isInvalidation)
		: [];
	if (
		hints !== undefined &&
		(!Array.isArray(hints) || invalidations.length !== hints.length)
	) {
		reportCallbackError(
			new RspcTransportError("invalid rspc invalidation hints"),
		);
	}
	const refreshed: { index: number; data: unknown }[] = [];
	if (offers?.length && Array.isArray(envelope.refreshed)) {
		const results = new Map<
			number,
			{ data?: unknown; input?: unknown } | undefined
		>();
		for (const entry of envelope.refreshed) {
			const index = entry?.index;
			if (!Number.isInteger(index) || index < 0 || index >= offers.length)
				continue;
			// A repeated index invalidates every copy, even if one lacked data.
			results.set(index, results.has(index) ? undefined : entry);
		}
		for (const [index, entry] of results) {
			const offer = offers[index];
			if (!offer || entry?.data === undefined) continue;
			const derived = "from" in offer;
			if (derived !== Object.hasOwn(entry, "input")) continue;
			const input = derived ? entry.input : offer.input;
			if (
				!invalidations.some(
					(h) =>
						equalJson(h.path, offer.path) &&
						(Object.hasOwn(h, "input")
							? equalJson(h.input, input)
							: !derived &&
								(!Object.hasOwn(h, "collectionV1") ||
									matchesCollection(h.collectionV1, input) === true)),
				)
			)
				continue;
			const data = derived ? { input, data: entry.data } : entry.data;
			for (const slot of offer.slots) refreshed.push({ index: slot, data });
		}
	}
	return { data: envelope.data, invalidations, refreshed };
}

/**
 * Reports an error thrown by a user callback. Prefers `globalThis.reportError`;
 * when it is missing (for example in Node SSR) it logs with `console.error`
 * instead of rethrowing, which would crash the process.
 */
export function reportCallbackError(err: unknown): void {
	try {
		const host = globalThis as { reportError?: (error: unknown) => void };
		if (typeof host.reportError === "function") host.reportError(err);
		else console.error("rspc: callback threw an error", err);
	} catch {
		// A broken reporter must never reject a confirmed write or a stream callback.
	}
}
