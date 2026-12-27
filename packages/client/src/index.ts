import {
  codecAt,
  type DecodedProcedures,
  decode,
  decodeError,
  failedSubscription,
  type ProcedureCodecs,
  requireSubscriptions,
  subscribe,
} from "./codec";
import {
  type ContextBindable,
  type ContextBindings,
  type ContextView,
  contextView,
  type RouterContext,
  type TransportContext,
  type ViewType,
  viewRuntimeKey,
} from "./context";
import { isRspcError } from "./error";
import { dynamicHeadersKey } from "./http-kit";
import { compileManifest, type OperationDescriptor, type OperationManifest } from "./manifest";
import {
  type AttemptPhase,
  attemptKey,
  type MutationAttempt,
  mutationAttempt,
  settleWrite,
  type TrackedOptions,
  WriteAttempt,
  type WriteOutcome,
} from "./outcome";
import { reportCallbackError } from "./protocol";
import { subscriptionIterator } from "./stream";
import type {
  CallOptions,
  ContextRequired,
  CursorDescriptor,
  CursorEntry,
  FreshnessMetadata,
  FreshQueryOptions,
  HasSubscriptions,
  IdleContext,
  InfiniteRefreshPage,
  IterateOptions,
  inferProcedureContext,
  inferProcedureMiddlewareError,
  MutationCallOptions,
  MutationResult,
  Procedure,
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
  TransportSubscriptionOptions,
  UnboundContext,
  Unsubscribable,
} from "./types";

export {
  type DecodedProcedures,
  type ProcedureCodec,
  type ProcedureCodecs,
  u64,
  type WireCodec,
} from "./codec";
export {
  type ContextBindable,
  type ContextBinding,
  type ContextBindings,
  type ContextIds,
  type ContextKey,
  type ContextProvider,
  type ContextSelection,
  type ContextTarget,
  type ContextValueArgs,
  type ContextView,
  type RouterContext,
  type TransportContext,
  type ViewRuntime,
  viewRuntimeKey,
  type ViewType,
  withContext,
} from "./context";
export * from "./download";
export * from "./error";
export type { FileContext, FileView } from "./file";
export * from "./http";
export type {
  OperationContextDescriptor,
  OperationDescriptor,
  OperationManifest,
} from "./manifest";
export {
  type AttemptPhase,
  type MutationAttempt,
  mutationAttempt,
  stampMutationError,
  type WriteAttempt,
  type WriteFailure,
  type WriteOutcome,
} from "./outcome";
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

type Resolver<P extends Procedure, Options, Result> =
  IsAny<P["input"]> extends true
    ? (input?: any, opts?: Options) => Result
    : null extends P["input"]
      ? (input?: P["input"], opts?: Options) => Result
      : (input: P["input"], opts?: Options) => Result;

// Strict mutation inputs: unit `()` (`null`) accepts `void` only (rejecting `mutate(null)` and
// accidental `onClick={mutate}`); `Option<T>` (`T | null`) requires explicit `mutate(null)`.
type MutationInput<P extends Procedure> =
  IsAny<P["input"]> extends true ? any : [P["input"]] extends [null] ? void : P["input"];

type MutationResolver<P extends Procedure, Options, Result> =
  IsAny<P["input"]> extends true
    ? (input?: any, opts?: Options) => Result
    : [P["input"]] extends [null]
      ? (input?: void, opts?: Options) => Result
      : (input: P["input"], opts?: Options) => Result;

type UnaryResolver<P extends Procedure> = Resolver<P, CallOptions, Promise<P["output"]>>;

declare const descriptor: unique symbol;
// A write can refresh only reads whose keys it declares too, optional or not.
type Context<P extends Procedure> = Required<inferProcedureContext<P>>;

/** Pass the object returned by this client's .at() directly to .execute(). */
export type QueryRequest<Output, C = unknown> = RefreshRequest & {
  readonly [descriptor]: (context: C) => Output;
};

type ExecuteOptions<R> = CallOptions & SingleFlightOptions & { refresh?: R };

type ExecuteResult<
  P extends Procedure,
  R extends readonly QueryRequest<unknown, Context<P>>[],
> = Omit<MutationResult<P["output"]>, "refreshed"> & {
  refreshed: {
    [K in keyof R]: ReturnType<R[K][typeof descriptor]> | undefined;
  };
};

type Execute<P extends Procedure> = <
  const R extends readonly QueryRequest<unknown, Context<P>>[] = [],
>(
  input: MutationInput<P>,
  options: ExecuteOptions<R>,
) => Promise<ExecuteResult<P, R>>;

type Outcome<P extends Procedure> = <
  const R extends readonly QueryRequest<unknown, Context<P>>[] = [],
>(
  ...args: IsAny<P["input"]> extends true
    ? [input?: any, options?: ExecuteOptions<R>]
    : [P["input"]] extends [null]
      ? [input?: void, options?: ExecuteOptions<R>]
      : [input: P["input"], options?: ExecuteOptions<R>]
) => Promise<WriteOutcome<ExecuteResult<P, R>, P["error"], inferProcedureMiddlewareError<P>>>;

interface QueryCalls<P extends Procedure> {
  query: UnaryResolver<P>;
}
interface MutationCalls<P extends Procedure> {
  mutate: MutationResolver<P, CallOptions, Promise<P["output"]>>;
  execute: Execute<P>;
  outcome: Outcome<P>;
}
interface SubscriptionCalls<P extends Procedure> {
  subscribe: Resolver<
    P,
    ResumeGated<P, SubscriptionOptions<P["output"], P["error"], inferProcedureMiddlewareError<P>>>,
    Unsubscribable
  >;
  iterate: Resolver<P, ResumeGated<P, IterateOptions>, SubscriptionIterator<P["output"]>>;
}

// An imperative client cannot wait for a value, so any idle or unbound key blocks the call.
type Callable<P extends Procedure, B, Calls> = [UnboundContext<P, B> | IdleContext<P, B>] extends [
  never,
]
  ? Calls
  : Record<keyof Calls, ContextRequired<UnboundContext<P, B> | IdleContext<P, B>>>;

export type ProcedureProxyMethods<
  P extends Procedure,
  B = unknown,
  Sub extends boolean = true,
> = P["kind"] extends "query"
  ? Callable<P, B, QueryCalls<P>> & {
      at: (input: P["input"]) => QueryRequest<P["output"], Context<P>>;
    }
  : P["kind"] extends "mutation"
    ? Callable<P, B, MutationCalls<P>>
    : P["kind"] extends "subscription"
      ? Sub extends true
        ? Callable<P, B, SubscriptionCalls<P>>
        : Record<"subscribe" | "iterate", (error: SubscriptionsRequired) => never>
      : never;

type ClientProceduresProxy<P extends Procedures, B, Sub extends boolean> = {
  [K in keyof P]: P[K] extends Procedure
    ? ProcedureProxyMethods<P[K], B, Sub>
    : P[K] extends Procedures
      ? ClientProceduresProxy<P[K], B, Sub>
      : never;
};

interface ClientView<P extends Procedures, Sub extends boolean> extends ViewType {
  readonly view: Client<P, this["bindings"], Sub>;
}

export type Client<
  P extends Procedures,
  B = unknown,
  Sub extends boolean = true,
> = ClientProceduresProxy<P, B, Sub> & ContextBindable<P, B, ClientView<P, Sub>>;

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
        httpPlanHash?: never;
        features?: never;
        cursors?: never;
        context?: never;
        singleFlight?: never;
        freshness?: never;
      }
    | ({
        manifest?: never;
        /** Generated structural contract digest (`contractHash` / `rpc.contractHash`). */
        contractHash?: string | undefined;
        /** Generated digest of how an HTTP plan serves the contract (`rpc.httpPlanHash`). */
        httpPlanHash?: string | undefined;
        /** Generated router-level runtime feature flags (`rpc.features`). */
        features?: RuntimeFeatures | undefined;
        /** Generated declarative pagination cursor descriptors (`rpc.cursors`). */
        cursors?: readonly CursorEntry[] | undefined;
        transport: T;
        /** Generated server eligibility metadata. Automatic refreshes require adapter opt-in. */
        singleFlight?: SingleFlight;
        /** Generated static freshness contract (`rpc.freshness`). */
        freshness?: FreshnessMetadata;
      } & ([RouterContextKeys<P>] extends [never]
        ? { context?: RouterContext | undefined }
        : {
            /** Generated call context metadata (`rpc.context`). */
            context: RouterContext;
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
  /** Generated digest of how an HTTP plan serves the contract. Compare it to detect skew. */
  readonly httpPlanHash: string | undefined;
  /** Generated router-level runtime feature flags, if supplied via `...rpc` or `manifest`. */
  readonly features: RuntimeFeatures | undefined;
  /** Look up a generated declarative pagination cursor descriptor by path segments. */
  cursorOf(path: readonly string[]): CursorDescriptor | undefined;
  /** Derive the runtime of a view with more context. */
  bind(bindings: ContextBindings): ClientRuntime;
  /** The client of this view. */
  readonly client: object;
  /** Values bound onto this view with `withContext`. Its calls send them. */
  readonly context: ContextView;
  /** Reads take encoded input so a cache adapter can reuse the value it hashed. */
  encodeInput(path: readonly string[], input: unknown): unknown;
  /** Decode single-flight refreshed slots using each target query's output codec. */
  readonly decodeRefreshed: (
    refresh: readonly RefreshRequest[] | undefined,
    refreshed: readonly RefreshedEntry[],
  ) => RefreshedEntry[];
  query(path: readonly string[], input: unknown, opts?: CallOptions): Promise<unknown>;
  queryFresh(
    path: readonly string[],
    input: unknown,
    opts?: FreshQueryOptions,
  ): Promise<QueryResult>;
  subscription(
    path: readonly string[],
    input: unknown,
    opts?: TransportSubscriptionOptions,
  ): Unsubscribable;
  iterate(
    path: readonly string[],
    input: unknown,
    opts?: IterateOptions,
  ): SubscriptionIterator<unknown>;
  /** The mutation input is an application value. Refresh offers are already encoded. */
  mutation(
    path: readonly string[],
    input: unknown,
    opts?: MutationCallOptions,
  ): Promise<MutationResult>;
  tryMutation(
    path: readonly string[],
    input: unknown,
    opts?: MutationCallOptions,
  ): Promise<MutationAttempt>;
  /** True when the underlying transport supports subscriptions. */
  readonly hasSubscriptions: boolean;
  /** True when the underlying transport resolves headers dynamically per request. */
  readonly hasDynamicHeaders: boolean;
  singleFlight: SingleFlight | undefined;
  freshness: FreshnessMetadata | undefined;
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

function decodeRefreshedSlots(
  codecs: ProcedureCodecs<any> | undefined,
  refresh: readonly RefreshRequest[] | undefined,
  refreshed: readonly RefreshedEntry[],
): RefreshedEntry[] {
  if (!codecs) return [...refreshed];
  const decoded: RefreshedEntry[] = [];
  for (const entry of refreshed) {
    const target = refresh?.[entry.index];
    if (!target) continue;
    try {
      const outCodec = codecAt(codecs, target.path)?.output;
      if (entry.pages) {
        const pages: InfiniteRefreshPage[] = entry.pages.map((page) =>
          page.unchanged ? page : { ...page, data: decode(outCodec, page.data) },
        );
        decoded.push({ ...entry, pages });
      } else if (entry.unchanged) {
        decoded.push(entry);
      } else {
        decoded.push({
          ...entry,
          data: decode(outCodec, entry.data),
        });
      }
    } catch (error) {
      // Drop just this slot. Its invalidation still drives a normal refetch.
      reportCallbackError(error);
    }
  }
  return decoded;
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
    httpPlanHash,
    features,
    cursors,
    context: metadata,
    singleFlight,
    freshness,
  } = compiled ?? options;
  const cursorMap = cursors?.length
    ? new Map<string, CursorDescriptor>(cursors.map(([path, desc]) => [JSON.stringify(path), desc]))
    : undefined;
  const writes: ClientRuntime["writes"] = new WeakMap();
  const rootState = view(contextView(metadata));
  return rootState.client as Client<DecodedProcedures<P, C>>;

  function view(context: ContextView): ClientRuntime {
    const descriptors = new WeakSet<RefreshRequest>();
    const forward = <T extends CallOptions>(
      path: readonly string[],
      opts?: T,
      attempt?: WriteAttempt,
    ) => {
      const bound = context.transport(path);
      if (!bound) return opts;
      if (!attempt) return { ...opts, context: bound };
      // Only attribute a failure to `"provider"` before the first dispatch/resolution finishes.
      // A retrying wrapper that invokes `resolve()` a second time stays `"unknown"`.
      // Restore the phase from before the first resolve: after a failed one it is `"provider"`,
      // and keeping that would report a later dispatched write as `"rejected"`.
      let before: AttemptPhase | undefined;
      const tracked: TransportContext = {
        ...bound,
        async resolve(signal) {
          const track = !attempt.dispatched && !attempt.contextResolved;
          before ??= attempt.phase;
          if (track) attempt.phase = "provider";
          const values = await bound.resolve(signal);
          attempt.contextResolved = true;
          if (track) attempt.phase = before;
          return values;
        },
      };
      return { ...opts, context: tracked };
    };
    // Missing context fails asynchronously like any other call that could not be sent.
    const send = <T extends CallOptions, R>(
      path: readonly string[],
      opts: T | undefined,
      run: (opts: ReturnType<typeof forward<T>>) => Promise<R>,
    ): Promise<R> => {
      let forwarded: ReturnType<typeof forward<T>>;
      try {
        forwarded = forward(path, opts);
      } catch (error) {
        return Promise.reject(error);
      }
      return run(forwarded);
    };
    const state: ClientRuntime = {
      operation: compiled?.operation,
      get root() {
        return rootState.client;
      },
      get client() {
        return client;
      },
      contractHash,
      httpPlanHash,
      features,
      cursorOf: (path) => cursorMap?.get(JSON.stringify(path)),
      bind: (bindings) => view(context.bind(bindings)),
      context,
      encodeInput(path, input) {
        const codec = codecAt(codecs, path)?.input;
        return codec && input !== undefined ? codec.encode(input) : input;
      },
      decodeRefreshed: (refresh, refreshed) => decodeRefreshedSlots(codecs, refresh, refreshed),
      query(path, input, opts) {
        compiled?.operation(path, "query");
        const codec = codecAt(codecs, path);
        const result = send(path, opts, (call) => transport.query(path, input, call));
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
        const raw = send(path, opts, (call) =>
          transport.queryFresh
            ? transport.queryFresh(path, input, call)
            : transport.query(path, input, call).then((data): QueryResult => ({ data })),
        );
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
        requireSubscriptions(transport);
        let call: ReturnType<typeof forward<TransportSubscriptionOptions>>;
        try {
          call = forward(path, opts);
        } catch (error) {
          return failedSubscription(opts, error);
        }
        return subscribe(transport, path, input, call, codecAt(codecs, path));
      },
      async tryMutation(path, input, opts) {
        // oxlint-disable-next-line typescript/unbound-method -- compares transport identity
        const attempt = new WriteAttempt(transport.mutation);
        const tracked: TrackedOptions = { ...opts, [attemptKey]: attempt };
        return settleWrite(attempt, opts?.signal, () => state.mutation(path, input, tracked));
      },
      async mutation(path, input, opts) {
        compiled?.operation(path, "mutation");
        const wire = codecs && !opts?.signal?.aborted ? state.encodeInput(path, input) : input;
        // oxlint-disable-next-line typescript/unbound-method -- compares transport identity
        const attempt = mutationAttempt(opts, transport.mutation);
        const call = forward(path, opts, attempt);
        if (attempt) attempt.phase = "custom";
        if (!codecs || opts?.signal?.aborted) return transport.mutation(path, input, call);
        const codec = codecAt(codecs, path);
        const refresh = opts?.refresh;
        const result = await transport.mutation(path, wire, call).catch((error) => {
          if (
            attempt &&
            isRspcError(error) &&
            (error.kind === "domain" || error.kind === "middleware")
          ) {
            attempt.answered = true;
          }
          throw decodeError(codec, error);
        });
        return {
          ...result,
          data: decode(codec?.output, result.data, result.change),
          refreshed: state.decodeRefreshed(refresh, result.refreshed),
        };
      },
      hasSubscriptions: typeof transport.subscription === "function",
      hasDynamicHeaders: Boolean(
        (transport as { [dynamicHeadersKey]?: boolean })[dynamicHeadersKey],
      ),
      singleFlight,
      freshness,
      writes,
    };

    function execute(target: readonly string[], input: unknown, opts?: TrackedOptions) {
      const refresh = opts?.refresh?.slice() ?? [];
      const size = refresh.length;
      if (refresh.some((request) => !descriptors.has(request))) {
        throw new TypeError("Pass .at() results from this rspc client directly to refresh");
      }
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
      const [input, opts] = args as [unknown, MutationCallOptions?];
      if (method === "at") {
        state.operation?.(target, "query");
        const request = Object.freeze({
          path: Object.freeze(target),
          input: state.encodeInput(target, input),
        });
        descriptors.add(request);
        return request;
      }
      if (method === "execute") return execute(target, input, opts);
      if (method === "outcome") return outcome(target, input, opts);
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
    const client: object = new Proxy(proxy, {
      get(target, key) {
        if (key === runtime) return state;
        if (key === viewRuntimeKey)
          return {
            context,
            bind: (next: ContextBindings) => state.bind(next).client,
            decodeRefreshed: state.decodeRefreshed,
          };
        return Reflect.get(target, key);
      },
    });
    return state;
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
