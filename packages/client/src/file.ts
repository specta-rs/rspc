import { type ContextBindable, type ContextKey, type ContextView, viewRuntime } from "./context";
import { orAbort, setContextHeaders } from "./http-kit";
import type { ContextRequired, FileRoute, IdleContext, UnboundContext } from "./types";

type FileOperation = { kind: "upload" | "download"; context?: unknown };

/** Nothing if a view with bindings `B` can call this file route, else an error naming the key. */
export type FileContext<P extends FileOperation, B> = [
  UnboundContext<P, B> | IdleContext<P, B>,
] extends [never]
  ? unknown
  : ContextRequired<UnboundContext<P, B> | IdleContext<P, B>>;

/** A client or TanStack utils whose bindings supply the context of a file route. */
export type FileView<P extends FileOperation, B> = ContextBindable<any, B, any> & FileContext<P, B>;

export function isRoute(value: object): value is FileRoute<any> {
  return "path" in value && typeof value.path === "string";
}

/** Resolve the context of a file route into its headers, failing like a procedure call. */
export async function applyFileContext(
  headers: Headers,
  route: FileRoute<any> | undefined,
  view: object | undefined,
  signal: AbortSignal | undefined,
): Promise<void> {
  const entries = Object.entries(route?.context ?? {});
  const context: ContextView | undefined = view && viewRuntime(view).context;
  if (!context) {
    if (!entries.length) return;
    throw new TypeError("This file operation needs a view from withContext()");
  }
  const required = Object.fromEntries(entries.map(([key, entry]) => [key, entry.required]));
  const call = context.transport(required);
  const values = call && (await orAbort(call.resolve(signal), signal));
  const keys: Record<string, ContextKey> = Object.fromEntries(
    entries.map(([key, entry]) => [
      key,
      {
        secret: entry.secret,
        http: entry.header,
        ...(entry.bearer ? { bearer: true } : {}),
      },
    ]),
  );
  // Like procedure calls, reject ambient headers of any registered key, not only of this route.
  setContextHeaders(headers, { keys: { ...call?.keys, ...keys } }, values);
}
