import type {
	CallOptions,
	Procedure,
	ProcedureKind,
	Procedures,
	SubscriptionOptions,
	Transport,
	Unsubscribable,
} from "./types";

export * from "./error";
export * from "./http";
export * from "./types";

export type ProcedureWithKind<V extends ProcedureKind> = Omit<
	Procedure,
	"kind"
> & { kind: V };

type IsAny<T> = 0 extends 1 & T ? true : false;

type UnaryResolver<P extends Procedure> =
	IsAny<P["input"]> extends true
		? (input?: any, opts?: CallOptions) => Promise<P["output"]>
		: [P["input"]] extends [null]
			? (input?: null, opts?: CallOptions) => Promise<P["output"]>
			: null extends P["input"]
				? (input?: P["input"], opts?: CallOptions) => Promise<P["output"]>
				: (input: P["input"], opts?: CallOptions) => Promise<P["output"]>;

type SubscriptionResolver<P extends Procedure> =
	IsAny<P["input"]> extends true
		? (
				input?: any,
				opts?: SubscriptionOptions<P["output"], P["error"]>,
			) => Unsubscribable
		: [P["input"]] extends [null]
			? (
					input?: null,
					opts?: SubscriptionOptions<P["output"], P["error"]>,
				) => Unsubscribable
			: null extends P["input"]
				? (
						input?: P["input"],
						opts?: SubscriptionOptions<P["output"], P["error"]>,
					) => Unsubscribable
				: (
						input: P["input"],
						opts?: SubscriptionOptions<P["output"], P["error"]>,
					) => Unsubscribable;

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

export interface ClientOptions {
	transport: Transport;
}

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
	options: ClientOptions,
): Client<P> {
	const { transport } = options;

	return createProceduresProxy<Client<P>>(({ args, path }) => {
		const methodKey = path[path.length - 1];
		if (!isClientMethod(methodKey) || path.length < 2) {
			throw new Error(`Invalid rspc client call at path "${path.join(".")}"`);
		}
		const transportMethod = clientMethodMap[methodKey];
		const procedurePath = path.slice(0, -1).join(".");
		const [input, opts] = args;
		return (transport[transportMethod] as any)(procedurePath, input, opts);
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
