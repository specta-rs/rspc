import { type ContextErrorReason, RspcFrameworkError } from "./error";
import type {
  BindingsOf,
  Procedures,
  Rebind,
  RefreshedEntry,
  RefreshRequest,
  RouterContextBindings,
} from "./types";

/** Arguments of [`ContextProvider.value`], which runs for every attempt of every call. */
export interface ContextValueArgs {
  signal: AbortSignal | undefined;
}

/**
 * Supplies the value of one `CallContext` key, separating a stable public identity from the
 * value sent with each call (PROTOCOL.md Section 8).
 */
export interface ContextProvider {
  /** Public and stable, for example a user ID. It goes into cache keys, so never use a token. */
  readonly id: string;
  /**
   * Resolve the value to send. A missing value (`null`, `undefined`, or `""`) rejects the call
   * locally with `BadContext` and never downgrades to anonymous. To call anonymously, bind `null`
   * instead of the provider.
   */
  readonly value: (
    args: ContextValueArgs,
  ) => string | null | undefined | Promise<string | null | undefined>;
}

/**
 * What `withContext` accepts for a key:
 * - a provider, or the plain string value of a key that is not secret
 * - `null`: known to be absent (calls anonymously when optional; idle when required)
 * - `undefined`: not known yet (reads wait; imperative calls reject)
 */
export type ContextBinding = ContextProvider | string | null | undefined;
export type ContextBindings = Readonly<Record<string, ContextBinding>>;

export interface ContextKey {
  /** A secret only accepts a provider, so its value cannot enter a cache key. */
  readonly secret: boolean;
  /** HTTP header name configured by `HttpPlan`, when exported from an HTTP plan. */
  readonly http?: string | undefined;
  /** True when `HttpPlan` frames this key with `Authorization: Bearer <token>`. */
  readonly bearer?: boolean | undefined;
}

/** Generated `rpc.context`: every key, and which procedures declare it (`true` if required). */
export interface RouterContext {
  readonly keys: Readonly<Record<string, ContextKey>>;
  readonly procedures: readonly (readonly [
    path: readonly string[],
    keys: Readonly<Record<string, boolean>>,
  ])[];
}

/** The context of one call as a transport sees it. */
export interface TransportContext {
  /** Metadata of every key the router declares, used or not. HTTP reads `http` and `bearer`. */
  readonly keys: Readonly<Record<string, ContextKey>>;
  /** Resolve this call's active values by key, rejecting if any value is missing or unusable. */
  resolve(signal?: AbortSignal): Promise<Readonly<Record<string, string>>>;
}

export type ContextIds = Readonly<Record<string, string | null>>;

/** How a view serves one procedure or file route. */
export interface ContextSelection {
  /** Known public identity by declared key. `undefined` when no known IDs apply. */
  readonly ids: ContextIds | undefined;
  /** Declared keys currently bound to `undefined` (waiting/loading). */
  readonly waitingFor: readonly string[];
  /** Declared required keys currently bound to `null` (known absent). */
  readonly absent: readonly string[];
  /** Declared keys that were never bound on this view. */
  readonly unbound: readonly string[];
  /** True when all declared keys are bound, but at least one is waiting or required-and-absent. */
  readonly idle: boolean;
}

/** A procedure path, or the keys of a file route (`true` if required). */
export type ContextTarget = readonly string[] | Readonly<Record<string, boolean>>;

/** Immutable bindings of one client view. */
export interface ContextView {
  bind(bindings: ContextBindings): ContextView;
  /** Every bound identity on this view, regardless of which procedure is called. */
  readonly bound: ContextSelection;
  select(target: ContextTarget): ContextSelection;
  /** The context to send, or `undefined` if the router declares none. Throws `BadContext` if incomplete. */
  transport(target: ContextTarget): TransportContext | undefined;
  /** True when any key of `target` is bound to a value, so a later attempt may send another one. */
  hasProvider(target: ContextTarget): boolean;
}

/**
 * A type-level function from bindings to the view that carries them. An implementation refers to
 * `this["bindings"]` in `view`.
 */
export interface ViewType {
  readonly bindings: unknown;
  readonly view: unknown;
}
declare const viewTypes: unique symbol;
/** Anything `withContext` can derive a view from: a client, or utils of a cache adapter. */
export interface ContextBindable<P extends Procedures, B, View extends ViewType> {
  readonly [viewTypes]: readonly [procedures: P, bindings: B, view: View];
}

/** Runtime counterpart of [`ContextBindable`]. */
export const viewRuntimeKey: unique symbol = Symbol.for("@rspc/client.view");
export interface ViewRuntime {
  readonly context: ContextView;
  bind(bindings: ContextBindings): object;
  readonly decodeRefreshed?: (
    refresh: readonly RefreshRequest[] | undefined,
    refreshed: readonly RefreshedEntry[],
  ) => RefreshedEntry[];
}

export function viewRuntime(view: object): ViewRuntime {
  const runtime = (view as { [viewRuntimeKey]?: ViewRuntime })[viewRuntimeKey];
  if (!runtime) throw new TypeError("Expected an rspc client or TanStack Query utils");
  return runtime;
}

type ViewWith<View extends ViewType, B> = (View & { readonly bindings: B })["view"];

/**
 * Derive an immutable view of a client or TanStack utils whose calls carry these values.
 *
 * ```ts
 * const session = withContext(api, { session: { id: user.id, value: () => getToken() } });
 * const workspace = withContext(session, { organization: "org_1" });
 * ```
 *
 * `null` represents known absence (calls anonymously when optional, stays idle when required).
 * `undefined` means the value is not known yet (reads wait, imperative calls reject).
 * Mentioning a key replaces any earlier binding of that key, including with `undefined`.
 */
export function withContext<
  P extends Procedures,
  B,
  View extends ViewType,
  const Next extends RouterContextBindings<P>,
>(
  view: ContextBindable<P, B, View>,
  bindings: BindingsOf<P, Next>,
): ViewWith<View, Rebind<B, Next>> {
  return viewRuntime(view).bind(bindings);
}

export function badContext(
  message: string,
  reason: ContextErrorReason,
  key?: string,
): RspcFrameworkError {
  return new RspcFrameworkError("BadContext", message, undefined, undefined, reason, key);
}

// Mirrors Rust `rspc_procedure::MAX_CONTEXT_VALUE_BYTES` and printable ASCII rule.
const MAX_CONTEXT_VALUE_BYTES = 16 * 1024;
const PORTABLE_VALUE = /^[!-~](?:[ -~]*[!-~])?$/;

async function resolveValue(key: string, provider: ContextProvider, signal?: AbortSignal) {
  const value = await provider.value({ signal });
  if (value === null || value === undefined || value === "") {
    throw badContext(
      `context "${key}" is bound to a provider that returned no value`,
      "missing",
      key,
    );
  }
  if (typeof value !== "string" || !PORTABLE_VALUE.test(value)) {
    throw badContext(
      `context "${key}" must be printable ASCII without surrounding spaces`,
      "invalid",
      key,
    );
  }
  if (value.length > MAX_CONTEXT_VALUE_BYTES) {
    throw badContext(
      `context "${key}" exceeds maximum length of ${MAX_CONTEXT_VALUE_BYTES} bytes`,
      "too_large",
      key,
    );
  }
  return [key, value] as const;
}

function toProvider(key: string, meta: ContextKey, binding: ContextProvider | string) {
  if (typeof binding === "string") {
    // The type system already rejects this. Untyped callers must not leak a secret into a cache key.
    if (meta.secret) throw new TypeError(`Context "${key}" is secret. Bind { id, value }`);
    if (binding === "") throw new TypeError(`Context "${key}" must not be an empty string`);
    return { id: binding, value: () => binding };
  }
  if (typeof binding?.id !== "string" || !binding.id || typeof binding.value !== "function") {
    throw new TypeError(`Context "${key}" must be bound to { id, value }`);
  }
  return binding;
}

const NO_KEYS: Readonly<Record<string, boolean>> = /* @__PURE__ */ Object.freeze({});
const isPath = (target: ContextTarget): target is readonly string[] => Array.isArray(target);

export function contextView(metadata: RouterContext | undefined): ContextView {
  const requirements = new Map(
    metadata?.procedures.map(([path, keys]) => [JSON.stringify(path), keys]),
  );
  const allKeys = Object.freeze({ ...metadata?.keys });
  type Bound = ReadonlyMap<string, ContextProvider | null | undefined>;
  const keysOf = (target: ContextTarget) =>
    isPath(target) ? (requirements.get(JSON.stringify(target)) ?? NO_KEYS) : target;

  function selection(
    keys: readonly string[],
    bound: Bound,
    required: (key: string) => boolean,
  ): ContextSelection {
    const ids: Record<string, string | null> = {};
    const waitingFor: string[] = [];
    const absent: string[] = [];
    const unbound: string[] = [];
    // Sorted so equal selections serialize identically.
    for (const key of keys.toSorted()) {
      const provider = bound.get(key);
      if (provider) ids[key] = provider.id;
      else if (provider === null) {
        if (required(key)) absent.push(key);
        else ids[key] = null;
      } else (bound.has(key) ? waitingFor : unbound).push(key);
    }
    return {
      ids: Object.keys(ids).length ? ids : undefined,
      waitingFor,
      absent,
      unbound,
      idle: unbound.length === 0 && (waitingFor.length > 0 || absent.length > 0),
    };
  }

  function view(bound: Bound): ContextView {
    return {
      bound: selection([...bound.keys()], bound, () => false),
      bind(bindings) {
        if (!metadata) {
          throw new TypeError(
            "withContext requires generated metadata. Pass ...rpc or manifest to createClient().",
          );
        }
        const next = new Map(bound);
        for (const [key, binding] of Object.entries(bindings)) {
          if (!Object.hasOwn(metadata.keys, key)) throw new TypeError(`Unknown context "${key}"`);
          next.set(key, binding == null ? binding : toProvider(key, metadata.keys[key], binding));
        }
        return view(next);
      },
      select(target) {
        const keys = keysOf(target);
        return selection(Object.keys(keys), bound, (key) => keys[key]);
      },
      hasProvider(target) {
        return Object.keys(keysOf(target)).some((name) => bound.get(name) != null);
      },
      transport(target) {
        const { ids = {}, waitingFor, absent, unbound } = this.select(target);
        const [key, problem] = unbound.length
          ? [unbound[0], "is not bound. Bind it with withContext()"]
          : waitingFor.length
            ? [waitingFor[0], "is not known yet"]
            : [absent[0], "is required and bound to null"];
        if (key !== undefined) throw badContext(`context "${key}" ${problem}`, "missing", key);
        if (!metadata) return undefined;
        return {
          keys: allKeys,
          async resolve(signal) {
            const providers = Object.keys(ids).flatMap((name) => {
              const provider = bound.get(name);
              return provider ? [resolveValue(name, provider, signal)] : [];
            });
            return Object.fromEntries(await Promise.all(providers));
          },
        };
      },
    };
  }
  return view(new Map());
}
