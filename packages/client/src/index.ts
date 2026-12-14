import type {
	CallOptions,
	HasProcedureContext,
	inferProcedureContext,
	inferProcedureMiddlewareError,
	MutationCallOptions,
	Procedure,
	ProcedureKind,
	Procedures,
	RouterContextKeys,
	SubscriptionOptions,
	Transport,
	Unsubscribable,
} from "./types";

export * from "./context";
export * from "./error";
export * from "./http";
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
	Omit<
		P["kind"] extends "mutation" ? MutationCallOptions : CallOptions,
		"context" | "contextHeaders"
	>,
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

export type ProcedureProxyMethods<P extends Procedure> =
	P["kind"] extends "query"
		? { query: UnaryResolver<P> }
		: P["kind"] extends "mutation"
			? { mutate: UnaryResolver<P> }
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

export type ClientOptions<P extends Procedures = Procedures> = [
	RouterContextKeys<P>,
] extends [never]
	? {
			transport: Transport;
			contextHeaders?: Readonly<Record<string, string>> | undefined;
		}
	: {
			transport: Transport;
			/**
			 * Mapping from context header key to HTTP header name.
			 * Import `contextHeaders` from your generated bindings file.
			 */
			contextHeaders: Readonly<Record<RouterContextKeys<P>, string>>;
		};

interface ProxyCallbackOptions {
	path: readonly string[];
	args: unknown[];
}

type ProxyCallback = (opts: ProxyCallbackOptions) => unknown;

const clientMethodMap = {
	query: "query",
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

export function createClient<P extends Procedures>(
	options: ClientOptions<P>,
): Client<P> {
	const { transport, contextHeaders } = options;

	return createProceduresProxy<Client<P>>(({ args, path }) => {
		const methodKey = path[path.length - 1];
		if (!isClientMethod(methodKey) || path.length < 2) {
			throw new Error(`Invalid rspc client call at path "${path.join(".")}"`);
		}
		const transportMethod = clientMethodMap[methodKey];
		const procedurePath = path.slice(0, -1).join(".");
		const [input, opts] = args as [unknown, CallOptions | undefined];
		const forwardedOpts =
			contextHeaders !== undefined ? { ...opts, contextHeaders } : opts;
		return (transport[transportMethod] as any)(
			procedurePath,
			input,
			forwardedOpts,
		);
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
