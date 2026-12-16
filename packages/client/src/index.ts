import {
	compileManifest,
	type OperationDescriptor,
	type OperationManifest,
} from "./manifest";
import type {
	CallOptions,
	HasProcedureContext,
	inferProcedureContext,
	inferProcedureMiddlewareError,
	MutationCallOptions,
	MutationResult,
	Procedure,
	ProcedureKind,
	Procedures,
	RefreshRequest,
	RouterContextKeys,
	SingleFlight,
	SingleFlightOptions,
	SubscriptionOptions,
	Transport,
	Unsubscribable,
} from "./types";

export * from "./context";
export * from "./error";
export * from "./http";
export type { OperationDescriptor, OperationManifest } from "./manifest";
export {
	decodeEnvelope,
	mutationResult,
	reportCallbackError,
} from "./protocol";
export * from "./types";

export type ProcedureWithKind<V extends ProcedureKind> = Omit<
	Procedure,
	"kind"
> & { kind: V };

type IsAny<T> = 0 extends 1 & T ? true : false;

type Resolver<P extends Procedure, Options, Result> =
	HasProcedureContext<P> extends true
		? (
				input: IsAny<P["input"]> extends true
					? any
					: [P["input"]] extends [null]
						? null | undefined
						: null extends P["input"]
							? P["input"] | undefined
							: P["input"],
				opts: Options & { context: inferProcedureContext<P> },
			) => Result
		: IsAny<P["input"]> extends true
			? (input?: any, opts?: Options & { context?: never }) => Result
			: [P["input"]] extends [null]
				? (input?: null, opts?: Options & { context?: never }) => Result
				: null extends P["input"]
					? (input?: P["input"], opts?: Options & { context?: never }) => Result
					: (input: P["input"], opts?: Options & { context?: never }) => Result;

type UnaryResolver<P extends Procedure> = Resolver<
	P,
	Omit<CallOptions, "context" | "contextHeaders">,
	Promise<P["output"]>
>;

type SubscriptionResolver<P extends Procedure> = Resolver<
	P,
	Omit<
		SubscriptionOptions<
			P["output"],
			P["error"],
			inferProcedureMiddlewareError<P>
		>,
		"context" | "contextHeaders"
	>,
	Unsubscribable
>;

declare const descriptor: unique symbol;
type Context<P extends Procedure> =
	HasProcedureContext<P> extends true ? inferProcedureContext<P> : unknown;

/** Pass the object returned by this client's .at() directly to .execute(). */
export type QueryRequest<Output, C = unknown> = RefreshRequest & {
	readonly [descriptor]: (context: C) => Output;
};

type Execute<P extends Procedure> = <
	const R extends readonly QueryRequest<unknown, Context<P>>[] = [],
>(
	input: P["input"],
	options: Omit<CallOptions, "context" | "contextHeaders"> &
		SingleFlightOptions & {
			refresh?: R;
		} & (HasProcedureContext<P> extends true
			? { context: Context<P> }
			: { context?: never }),
) => Promise<
	Omit<MutationResult<P["output"]>, "refreshed"> & {
		refreshed: {
			[K in keyof R]: ReturnType<R[K][typeof descriptor]> | undefined;
		};
	}
>;

export type ProcedureProxyMethods<P extends Procedure> =
	P["kind"] extends "query"
		? {
				query: UnaryResolver<P>;
				at: (input: P["input"]) => QueryRequest<P["output"], Context<P>>;
			}
		: P["kind"] extends "mutation"
			? { mutate: UnaryResolver<P>; execute: Execute<P> }
			: P["kind"] extends "subscription"
				? { subscribe: SubscriptionResolver<P> }
				: never;

type ClientProceduresProxy<P extends Procedures> = {
	[K in keyof P]: P[K] extends Procedure
		? ProcedureProxyMethods<P[K]>
		: P[K] extends Procedures
			? ClientProceduresProxy<P[K]>
			: never;
};

export type Client<P extends Procedures> = ClientProceduresProxy<P>;

export type ClientOptions<P extends Procedures = Procedures> =
	| {
			transport: Transport;
			manifest: OperationManifest<P>;
			contextHeaders?: never;
			singleFlight?: never;
	  }
	| ({
			manifest?: never;
			transport: Transport;
			/** Generated server eligibility metadata. Automatic refreshes require adapter opt-in. */
			singleFlight?: SingleFlight;
	  } & ([RouterContextKeys<P>] extends [never]
			? {
					contextHeaders?: Readonly<Record<string, string>> | undefined;
				}
			: {
					/**
					 * Mapping from context header key to HTTP header name.
					 * Import `contextHeaders` from your generated bindings file.
					 */
					contextHeaders: Readonly<Record<RouterContextKeys<P>, string>>;
				}));

interface ProxyCallbackOptions {
	path: readonly string[];
	args: unknown[];
}

type ProxyCallback = (opts: ProxyCallbackOptions) => unknown;

const clientMethodMap = {
	query: "query",
	at: "at",
	execute: "execute",
	mutate: "mutation",
	subscribe: "subscription",
} as const;

function isClientMethod(
	key: string | undefined,
): key is keyof typeof clientMethodMap {
	return key !== undefined && Object.hasOwn(clientMethodMap, key);
}

export function createProceduresProxy<T>(
	callback: ProxyCallback,
	path: readonly string[] = [],
): T {
	// Fresh target per proxy avoids shared module-level mutable state (PROTOCOL.md CLIENT-11).
	const target = () => {};
	const isCallableLeaf =
		path.length >= 2 && isClientMethod(path[path.length - 1]);

	return new Proxy(target, {
		get(_, key) {
			if (typeof key !== "string") {
				if (key === Symbol.toStringTag) return "rspcClient";
				return undefined;
			}
			// Guard against Promise/thenable checks (`await getClient()`) and JSON/string coercion.
			if (key === "then" || key === "toJSON") {
				return undefined;
			}
			if (key === "toString" || key === "valueOf") {
				return () => `[rspcClient ${path.join(".")}]`;
			}
			// Support `.call`, `.apply`, and `.bind` on detached procedure methods.
			if (isCallableLeaf) {
				if (key === "call") {
					return (_thisArg: unknown, ...args: unknown[]) =>
						callback({ path, args });
				}
				if (key === "apply") {
					return (_thisArg: unknown, argArray?: unknown[]) =>
						callback({ path, args: argArray ?? [] });
				}
				if (key === "bind") {
					return (_thisArg: unknown, ...boundArgs: unknown[]) =>
						(...moreArgs: unknown[]) =>
							callback({ path, args: [...boundArgs, ...moreArgs] });
				}
			}
			return createProceduresProxy(callback, [...path, key]);
		},
		apply(_1, _2, args) {
			return callback({ args, path });
		},
	}) as T;
}

/** Per-client state shared by cache adapters, including sibling adapter instances. */
const runtime = Symbol.for("@rspc/client.runtime");
export interface ClientRuntime {
	/** Look up generated metadata by exact path and kind when the client has a manifest. */
	operation?: (
		path: readonly string[],
		kind: ProcedureKind,
	) => OperationDescriptor;
	mutation: Transport["mutation"];
	singleFlight: SingleFlight | undefined;
	writes: WeakMap<object, { generation: number; active: number }>;
}
export function clientRuntime(client: object): ClientRuntime {
	const state = (client as { [runtime]?: ClientRuntime })[runtime];
	if (!state) {
		throw new TypeError(
			"Expected a client from createClient(). Client wrappers must forward symbol properties.",
		);
	}
	return state;
}

export function createClient<P extends Procedures>(
	options: ClientOptions<P>,
): Client<P> {
	const { transport, contextHeaders } = options;
	const compiled = options.manifest && compileManifest(options.manifest);
	function prepare(
		path: readonly string[],
		kind: ProcedureKind,
		opts?: MutationCallOptions,
	) {
		if (compiled) return compiled.prepare(path, kind, opts);
		return contextHeaders !== undefined ? { ...opts, contextHeaders } : opts;
	}
	// Object spread preserves the type brand even if the caller changes the path.
	const descriptors = new WeakSet<RefreshRequest>();

	const state: ClientRuntime = {
		operation: compiled?.operation,
		mutation: (path, input, opts) =>
			transport.mutation(path, input, prepare(path, "mutation", opts)),
		singleFlight: compiled?.singleFlight ?? options.singleFlight,
		writes: new WeakMap(),
	};
	const proxy = createProceduresProxy<Client<P>>(({ args, path }) => {
		const method = path[path.length - 1];
		if (!isClientMethod(method) || path.length < 2) {
			throw new Error(`Invalid rspc client call at path "${path.join(".")}"`);
		}
		const target = path.slice(0, -1);
		const [input, opts] = args as [unknown, MutationCallOptions?];
		if (method === "at") {
			state.operation?.(target, "query");
			const request = Object.freeze({ path: Object.freeze(target), input });
			descriptors.add(request);
			return request;
		}
		if (method === "execute") {
			const refresh = opts?.refresh ?? [];
			const size = refresh.length;
			if (refresh.some((request) => !descriptors.has(request))) {
				throw new TypeError(
					"Pass .at() results from this rspc client directly to refresh",
				);
			}
			return state.mutation(target, input, opts).then((result) => {
				const slots = new Array(size).fill(undefined);
				for (const { index, data } of result.refreshed) slots[index] = data;
				return { ...result, refreshed: slots };
			});
		}
		if (method === "mutate")
			return state.mutation(target, input, opts).then((result) => result.data);
		const forwarded = prepare(target, clientMethodMap[method], opts);
		if (method === "query") return transport.query(target, input, forwarded);
		return transport.subscription(target, input, forwarded);
	});
	return new Proxy(proxy, {
		get(target, key) {
			return key === runtime ? state : Reflect.get(target, key);
		},
	});
}

export function traverseClient<P extends Procedure>(
	client: Client<any>,
	path: readonly string[],
): ProcedureProxyMethods<P> {
	let current: any = client;
	for (const segment of path) {
		current = current[segment];
	}
	return current as ProcedureProxyMethods<P>;
}
