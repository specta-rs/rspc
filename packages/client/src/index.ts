import { type Bindings, type ContextResolver, contextResolver } from "./bindings";
import {
  codecAt,
  type DecodedProcedures,
  decode,
  decodeError,
  failedSubscription,
  type ProcedureCodecs,
  requireSubscriptions,
  subscribe,
  type WireOf,
} from "./codec";
import { isRspcError, type RspcMutationError } from "./error";
import { dynamicHeadersKey, requiredContextKey } from "./http-kit";
import { compileManifest, type OperationDescriptor, type OperationManifest } from "./manifest";
import {
  attemptKey,
  stampMutationError,
  type TrackedOptions,
  WriteAttempt,
  type WriteOutcome,
} from "./outcome";
import { reportCallbackError } from "./protocol";
import { subscriptionIterator } from "./stream";
import type {
  CallOptions,
  ChangeEvent,
  ContextBindings,
  ContextField,
  CursorDescriptor,
  CursorEntry,
  FreshnessMetadata,
  FreshQueryOptions,
  HasProcedureContext,
  HasSubscriptions,
  InfiniteRefreshPage,
  IterateOptions,
  inferProcedureContext,
  inferProcedureMiddlewareError,
  MutationCallOptions,
  MutationResult,
  Procedure,
  ProcedureContext,
  ProcedureKind,
  Procedures,
  QueryResult,
  RefreshedEntry,
  RefreshRequest,
  ResumeGated,
  RouterContextKeys,
  RuntimeFeatures,
  SingleFlight,
  SingleFlightOptions,
  SubscriptionCapableTransport,
  SubscriptionIterator,
  SubscriptionOptions,
  SubscriptionsRequired,
  Transport,
  Unsubscribable,
} from "./types";

export {
  type DecodedProcedures,
  type ProcedureCodec,
  type ProcedureCodecs,
  u64,
  type WireCodec,
} from "./codec";
export * from "./context";
export * from "./download";
export * from "./error";
export * from "./http";
export type { OperationDescriptor, OperationManifest } from "./manifest";
export type { WriteFailure, WriteOutcome } from "./outcome";
export {
  decodeEnvelope,
  mutationResult,
  parseChangeFeedEvent,
  queryResult,
  reportCallbackError,
} from "./protocol";
export { type ParsedRevision, parseRevision, tagsHit } from "./revision";
export * from "./types";
export * from "./upload";

export type ProcedureWithKind<V extends ProcedureKind> = Omit<Procedure, "kind"> & { kind: V };

type IsAny<T> = 0 extends 1 & T ? true : false;

type Resolver<P extends Procedure, B, Options, Result> =
  ContextField<P, B> extends { context: unknown }
    ? (
        input: null extends P["input"] ? P["input"] | undefined : P["input"],
        opts: Options & ContextField<P, B>,
      ) => Result
    : IsAny<P["input"]> extends true
      ? (input?: any, opts?: Options & ContextField<P, B>) => Result
      : null extends P["input"]
        ? (input?: P["input"], opts?: Options & ContextField<P, B>) => Result
        : (input: P["input"], opts?: Options & ContextField<P, B>) => Result;

type UnaryResolver<P extends Procedure, B> = Resolver<
  P,
  B,
  Omit<CallOptions, "context" | "contextHeaders">,
  Promise<P["output"]>
>;

type SubscriptionResolver<P extends Procedure, B> = Resolver<
  P,
  B,
  ResumeGated<
    P,
    Omit<
      SubscriptionOptions<P["output"], P["error"], inferProcedureMiddlewareError<P>>,
      "context" | "contextHeaders"
    >
  >,
  Unsubscribable
>;

declare const descriptor: unique symbol;
declare const source: unique symbol;
type Context<P extends Procedure> =
  HasProcedureContext<P> extends true ? inferProcedureContext<P> : unknown;

/**
 * Pass the object returned by this client's .at() or .fromResult() directly to .execute().
 * `S` is what the mutation's wire result must look like for a result offer.
 */
export type QueryRequest<Output, C = unknown, S = unknown> = RefreshRequest & {
  readonly [descriptor]: (context: C) => Output;
  readonly [source]: (result: S) => void;
};

type Nested<K extends readonly string[], V> = K extends readonly [
  infer H extends string,
  ...infer T extends readonly string[],
]
  ? { readonly [X in H]: Nested<T, V> }
  : V;

/** Result offers a mutation accepts: their source must exist on its wire result. */
export type MutationRefresh<P extends Procedure> = readonly QueryRequest<
  unknown,
  Context<P>,
  WireOf<P>["output"]
>[];

type ExecuteOptions<P extends Procedure, R, B> = Omit<CallOptions, "context" | "contextHeaders"> &
  SingleFlightOptions & { refresh?: R } & ContextField<P, B>;

type ExecuteResult<P extends Procedure, R extends MutationRefresh<P>> = Omit<
  MutationResult<P["output"]>,
  "refreshed"
> & {
  refreshed: {
    [K in keyof R]: ReturnType<R[K][typeof descriptor]> | undefined;
  };
};

type Execute<P extends Procedure, B> = <const R extends MutationRefresh<P> = []>(
  input: P["input"],
  options: ExecuteOptions<P, R, B>,
) => Promise<ExecuteResult<P, R>>;

type Outcome<P extends Procedure, B> = <const R extends MutationRefresh<P> = []>(
  input: P["input"],
  ...args: ContextField<P, B> extends { context: unknown }
    ? [options: ExecuteOptions<P, R, B>]
    : [options?: ExecuteOptions<P, R, B>]
) => Promise<WriteOutcome<ExecuteResult<P, R>, P["error"], inferProcedureMiddlewareError<P>>>;

export type ProcedureProxyMethods<
  P extends Procedure,
  B = unknown,
  Sub extends boolean = true,
> = P["kind"] extends "query"
  ? {
      query: UnaryResolver<P, B>;
      at: (input: P["input"]) => QueryRequest<P["output"], Context<P>>;
      /**
       * Offer this query with one scalar of the mutation's wire result as its whole input:
       * `fromResult("id")` reads `result.id`, `fromResult()` the result itself.
       */
      fromResult: <const K extends readonly string[]>(
        ...field: WireOf<P>["input"] extends string | number ? K : never
      ) => QueryRequest<P["output"], Context<P>, Nested<K, WireOf<P>["input"]>> & {
        readonly from: K;
      };
    }
  : P["kind"] extends "mutation"
    ? {
        mutate: UnaryResolver<P, B>;
        execute: Execute<P, B>;
        outcome: Outcome<P, B>;
      }
    : P["kind"] extends "subscription"
      ? Sub extends true
        ? {
            subscribe: SubscriptionResolver<P, B>;
            iterate: Resolver<
              P,
              B,
              ResumeGated<P, Omit<IterateOptions, "context" | "contextHeaders">>,
              SubscriptionIterator<P["output"]>
            >;
          }
        : Record<"subscribe" | "iterate", (error: SubscriptionsRequired) => never>
      : never;

type ClientProceduresProxy<P extends Procedures, B, Sub extends boolean> = {
  [K in keyof P]: P[K] extends Procedure
    ? ProcedureProxyMethods<P[K], B, Sub>
    : P[K] extends Procedures
      ? ClientProceduresProxy<P[K], B, Sub>
      : never;
};

declare const clientTypes: unique symbol;
export type Client<
  P extends Procedures,
  B = unknown,
  Sub extends boolean = true,
> = ClientProceduresProxy<P, B, Sub> & {
  readonly [clientTypes]: readonly [P, B, Sub];
};

type ValueAt<T, K> = K extends keyof T ? T[K] : undefined;
type WithFallback<Value, Previous> =
  | Exclude<Value, undefined>
  | (undefined extends Value ? Previous : never);

// Distribute over alternative bindings so a possible null override stays visible.
type MergeBindings<Prev, Next> = Next extends unknown
  ? {
      [K in keyof Prev | keyof Next]: WithFallback<ValueAt<Next, K>, ValueAt<Prev, K>>;
    }
  : never;

/** Derive an immutable view. Undefined inherits, null explicitly requests anonymous access. */
export function withContext<
  P extends Procedures,
  B,
  Sub extends boolean,
  const Next extends ContextBindings<P>,
>(
  client: Client<P, B, Sub>,
  bindings: Next & Record<Exclude<keyof Next, RouterContextKeys<P>>, never>,
): Client<P, MergeBindings<B, Next>, Sub> {
  return clientRuntime(client).bind(bindings) as Client<P, MergeBindings<B, Next>, Sub>;
}

export type ClientOptions<
  P extends Procedures = Procedures,
  C extends ProcedureCodecs<P> | undefined = undefined,
  T extends Transport = Transport,
> = { codecs?: C } & (C extends undefined ? unknown : { codecs: C }) &
  (
    | {
        transport: T;
        manifest: OperationManifest<P>;
        contractHash?: never;
        features?: never;
        cursors?: never;
        procedureContext?: never;
        contextHeaders?: never;
        singleFlight?: never;
        freshness?: never;
      }
    | ({
        manifest?: never;
        /** Generated structural contract digest (`contractHash` / `rpc.contractHash`). */
        contractHash?: string | undefined;
        /** Generated router-level runtime feature flags (`rpc.features`). */
        features?: RuntimeFeatures | undefined;
        /** Generated declarative pagination cursor descriptors (`rpc.cursors`). */
        cursors?: readonly CursorEntry[] | undefined;
        procedureContext?: ProcedureContext;
        transport: T;
        /** Generated server eligibility metadata. Automatic refreshes require adapter opt-in. */
        singleFlight?: SingleFlight;
        /** Generated static freshness contract (`rpc.freshness`). */
        freshness?: FreshnessMetadata;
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
          }))
  );

interface ProxyCallbackOptions {
  path: readonly string[];
  args: unknown[];
}

type ProxyCallback = (opts: ProxyCallbackOptions) => unknown;

const clientMethodMap = {
  query: "query",
  at: "at",
  fromResult: "fromResult",
  execute: "execute",
  outcome: "outcome",
  mutate: "mutation",
  subscribe: "subscription",
  iterate: "subscription",
} as const;

function isClientMethod(key: string | undefined): key is keyof typeof clientMethodMap {
  return key !== undefined && Object.hasOwn(clientMethodMap, key);
}

function createProxyTarget() {
  // Fresh target per proxy avoids shared module-level mutable state (PROTOCOL.md CLIENT-11).
  return () => {};
}

export function createProceduresProxy<T>(callback: ProxyCallback, path: readonly string[] = []): T {
  const target = createProxyTarget();
  const isCallableLeaf = path.length >= 2 && isClientMethod(path[path.length - 1]);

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
          return (_thisArg: unknown, ...args: unknown[]) => callback({ path, args });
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
  operation?: (path: readonly string[], kind: ProcedureKind) => OperationDescriptor;
  readonly root: object;
  /** Generated structural contract digest, if supplied via `...rpc` or `manifest`. */
  readonly contractHash: string | undefined;
  /** Generated router-level runtime feature flags, if supplied via `...rpc` or `manifest`. */
  readonly features: RuntimeFeatures | undefined;
  /** Look up a generated declarative pagination cursor descriptor by path segments. */
  cursorOf(path: readonly string[]): CursorDescriptor | undefined;
  bind(bindings: Bindings): object;
  /** Context header providers bound onto this client view via `withContext`. */
  boundContext: ContextResolver["bound"];
  /** Declared context header key -> HTTP header name map. */
  readonly contextHeaders: Readonly<Record<string, string>> | undefined;
  resolveContext: ContextResolver["resolve"];
  /** Reads take encoded input so a cache adapter can reuse the value it hashed. */
  encodeInput(path: readonly string[], input: unknown): unknown;
  query: Transport["query"];
  queryFresh(
    path: readonly string[],
    input: unknown,
    opts?: FreshQueryOptions,
  ): Promise<QueryResult>;
  subscription: NonNullable<Transport["subscription"]>;
  iterate(
    path: readonly string[],
    input: unknown,
    opts?: IterateOptions,
  ): SubscriptionIterator<unknown>;
  /** The mutation input is an application value. Refresh offers are already encoded. */
  mutation: Transport["mutation"];
  tryMutation(
    path: readonly string[],
    input: unknown,
    opts?: MutationCallOptions,
  ): Promise<
    | { ok: true; value: MutationResult }
    | {
        ok: false;
        error: RspcMutationError<unknown, unknown>;
        change: ChangeEvent | undefined;
        unanswered: boolean;
      }
  >;
  /** True when the underlying transport supports subscriptions. */
  readonly hasSubscriptions: boolean;
  /** True when the underlying transport resolves headers dynamically per request. */
  readonly hasDynamicHeaders: boolean;
  singleFlight: SingleFlight | undefined;
  freshness: FreshnessMetadata | undefined;
  writes: WeakMap<object, { generation: number; active: number }>;
  /** Whether this client view issued the descriptor through .at() or .fromResult(). */
  owns(request: RefreshRequest): boolean;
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

export function createClient<
  P extends Procedures,
  const C extends ProcedureCodecs<NoInfer<P>> | undefined = undefined,
>(options: ClientOptions<P, C, SubscriptionCapableTransport>): Client<DecodedProcedures<P, C>>;
export function createClient<
  P extends Procedures,
  const C extends ProcedureCodecs<NoInfer<P>> | undefined = undefined,
>(
  options: ClientOptions<P, C>,
): Client<DecodedProcedures<P, C>, unknown, HasSubscriptions<P> extends true ? false : true>;
export function createClient<
  P extends Procedures,
  const C extends ProcedureCodecs<NoInfer<P>> | undefined = undefined,
>(options: ClientOptions<P, C>): Client<DecodedProcedures<P, C>, unknown, boolean> {
  const { transport, codecs } = options;
  const compiled = options.manifest && compileManifest(options.manifest);
  const {
    contractHash,
    features,
    cursors,
    contextHeaders,
    singleFlight,
    procedureContext,
    freshness,
  } = compiled ?? options;
  // Per-procedure required context keys, so a provider resolving to null/undefined fails locally.
  const requiredContext =
    procedureContext &&
    new Map(
      procedureContext.map(([path, keys]) => [
        JSON.stringify(path),
        new Set(keys.flatMap(([key, required]) => (required ? [key] : []))),
      ]),
    );
  const forward = <T extends CallOptions>(path: readonly string[], opts?: T) => {
    const required = requiredContext?.get(JSON.stringify(path));
    if (contextHeaders === undefined && required === undefined) return opts;
    return { ...opts, ...(contextHeaders && { contextHeaders }), [requiredContextKey]: required };
  };
  const cursorMap = cursors?.length
    ? new Map<string, CursorDescriptor>(cursors.map(([path, desc]) => [JSON.stringify(path), desc]))
    : undefined;
  const writes: ClientRuntime["writes"] = new WeakMap();
  const root = view(contextResolver(procedureContext, contextHeaders));
  return root;

  function view(context: ContextResolver): Client<DecodedProcedures<P, C>> {
    const descriptors = new WeakSet<RefreshRequest>();
    const state: ClientRuntime = {
      operation: compiled?.operation,
      get root() {
        return root;
      },
      contractHash,
      features,
      cursorOf: (path) => cursorMap?.get(JSON.stringify(path)),
      bind: (bindings) => view(context.bind(bindings)),
      boundContext: () => context.bound(),
      contextHeaders,
      resolveContext: (...args) => context.resolve(...args),
      encodeInput(path, input) {
        const codec = codecAt(codecs, path)?.input;
        return codec && input !== undefined ? codec.encode(input) : input;
      },
      query(path, input, opts) {
        compiled?.operation(path, "query");
        const codec = codecAt(codecs, path);
        const result = transport.query(path, input, forward(path, opts));
        return codec
          ? result.then(
              (data) => decode(codec.output, data),
              (error) => {
                throw decodeError(codec, error);
              },
            )
          : result;
      },
      queryFresh(path, input, opts) {
        compiled?.operation(path, "query");
        const codec = codecAt(codecs, path);
        const raw = transport.queryFresh
          ? transport.queryFresh(path, input, forward(path, opts))
          : transport
              .query(path, input, forward(path, opts))
              .then((data): QueryResult => ({ data }));
        return codec
          ? raw.then(
              (res): QueryResult =>
                res.unchanged
                  ? res
                  : {
                      data: decode(codec.output, res.data),
                      ...(res.fresh ? { fresh: res.fresh } : {}),
                    },
              (error) => {
                throw decodeError(codec, error);
              },
            )
          : raw;
      },
      iterate(path, input, opts) {
        requireSubscriptions(transport);
        return subscriptionIterator(state, path, input, opts);
      },
      subscription(path, input, opts) {
        compiled?.operation(path, "subscription");
        return subscribe(transport, path, input, forward(path, opts), codecAt(codecs, path));
      },
      async tryMutation(path, input, opts) {
        // oxlint-disable-next-line typescript/unbound-method -- compares transport identity
        const attempt = new WriteAttempt(transport.mutation);
        const tracked: TrackedOptions = { ...opts, [attemptKey]: attempt };
        try {
          if (opts?.signal?.aborted) throw opts.signal.reason;
          return { ok: true, value: await state.mutation(path, input, tracked) };
        } catch (error) {
          const writeOutcome = attempt.failed(error, opts?.signal);
          const unknown = writeOutcome.write === "unknown";
          const response = unknown && isRspcError(error) ? error : undefined;
          const answered =
            attempt.answered || response?.kind === "domain" || response?.kind === "middleware";
          return {
            ok: false,
            error: stampMutationError(error, writeOutcome.write),
            change: response?.change,
            unanswered: unknown && !answered,
          };
        }
      },
      async mutation(path, input, opts) {
        compiled?.operation(path, "mutation");
        const wire = codecs && !opts?.signal?.aborted ? state.encodeInput(path, input) : input;
        const attempt = (opts as TrackedOptions)?.[attemptKey];
        if (attempt) attempt.phase = "custom";
        if (!codecs || opts?.signal?.aborted)
          return transport.mutation(path, input, forward(path, opts));
        const codec = codecAt(codecs, path);
        const refresh = opts?.refresh;
        const result = await transport.mutation(path, wire, forward(path, opts)).catch((error) => {
          if (
            attempt &&
            isRspcError(error) &&
            (error.kind === "domain" || error.kind === "middleware")
          ) {
            attempt.answered = true;
          }
          throw decodeError(codec, error);
        });
        const refreshed: RefreshedEntry[] = [];
        for (const entry of result.refreshed) {
          const target = refresh?.[entry.index];
          if (!target) continue;
          try {
            const outCodec = codecAt(codecs, target.path)?.output;
            if (entry.pages) {
              const pages: InfiniteRefreshPage[] = entry.pages.map((page) =>
                page.unchanged ? page : { ...page, data: decode(outCodec, page.data) },
              );
              refreshed.push({ ...entry, pages });
            } else if (entry.unchanged) {
              refreshed.push(entry);
            } else {
              refreshed.push({
                ...entry,
                data: decode(outCodec, entry.data),
              });
            }
          } catch (error) {
            // Drop just this slot. Its invalidation still drives a normal refetch.
            reportCallbackError(error);
          }
        }
        return {
          ...result,
          data: decode(codec?.output, result.data, result.change),
          refreshed,
        };
      },
      hasSubscriptions: typeof transport.subscription === "function",
      hasDynamicHeaders: Boolean(
        (transport as { [dynamicHeadersKey]?: boolean })[dynamicHeadersKey],
      ),
      singleFlight,
      freshness,
      writes,
      owns: (request) => descriptors.has(request),
    };

    function resolve(target: readonly string[], callOpts?: TrackedOptions) {
      const resolved = state.resolveContext(target, callOpts?.context);
      return resolved === callOpts?.context ? callOpts : { ...callOpts, context: resolved };
    }
    function execute(target: readonly string[], input: unknown, opts?: TrackedOptions) {
      const refresh = opts?.refresh?.slice() ?? [];
      const size = refresh.length;
      if (refresh.some((request) => !descriptors.has(request))) {
        throw new TypeError(
          "Pass .at() or .fromResult() results from this rspc client directly to refresh",
        );
      }
      opts = resolve(target, opts);
      if (opts?.refresh) opts = { ...opts, refresh };
      return state.mutation(target, input, opts).then((result) => {
        const slots = Array.from({ length: size });
        for (const { index, data } of result.refreshed) slots[index] = data;
        return { ...result, refreshed: slots };
      });
    }

    async function outcome(target: readonly string[], input: unknown, opts?: MutationCallOptions) {
      // oxlint-disable-next-line typescript/unbound-method -- identity check against transport.mutation
      const attempt = new WriteAttempt(transport.mutation);
      try {
        if (opts?.signal?.aborted) throw opts.signal.reason;
        const result = await execute(target, input, {
          ...opts,
          [attemptKey]: attempt,
        });
        return { write: "acknowledged", result };
      } catch (cause) {
        return attempt.failed(cause, opts?.signal);
      }
    }

    const proxy = createProceduresProxy<Client<DecodedProcedures<P, C>>>(({ args, path }) => {
      const method = path[path.length - 1];
      if (!isClientMethod(method) || path.length < 2) {
        throw new Error(`Invalid rspc client call at path "${path.join(".")}"`);
      }
      const target = path.slice(0, -1);
      const [input, callOpts] = args as [unknown, MutationCallOptions?];
      if (method === "at" || method === "fromResult") {
        state.operation?.(target, "query");
        if (
          method === "fromResult" &&
          (args.length > 4 || args.some((n) => !n || typeof n !== "string"))
        )
          throw new TypeError("fromResult takes at most 4 non-empty member names");
        const request = Object.freeze({
          path: Object.freeze(target),
          ...(method === "at"
            ? { input: state.encodeInput(target, input) }
            : { from: Object.freeze([...args] as string[]) }),
        });
        descriptors.add(request);
        return request;
      }
      if (method === "execute") return execute(target, input, callOpts);
      if (method === "outcome") return outcome(target, input, callOpts);
      const opts = resolve(target, callOpts);
      if (method === "mutate")
        return state.mutation(target, input, opts).then((result) => result.data);
      let wire: unknown;
      try {
        wire = opts?.signal?.aborted ? input : state.encodeInput(target, input);
      } catch (error) {
        if (method === "iterate") throw error;
        return method === "query" ? Promise.reject(error) : failedSubscription(opts, error);
      }
      if (method === "query") return state.query(target, wire, opts);
      if (method === "iterate") return state.iterate(target, wire, opts);
      return state.subscription(target, wire, opts);
    });
    return new Proxy(proxy, {
      get(target, key) {
        return key === runtime ? state : Reflect.get(target, key);
      },
    });
  }
}
export function traverseClient<P extends Procedure>(
  client: Client<any, any, boolean>,
  path: readonly string[],
): ProcedureProxyMethods<P> {
  let current: any = client;
  for (const segment of path) {
    current = current[segment];
  }
  return current as ProcedureProxyMethods<P>;
}
