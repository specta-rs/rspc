import {
  createClient,
  httpTransport,
  type inferProcedureError,
  type inferProcedureInput,
  type inferProcedureOutput,
} from "@rspc/client";
import { subscriptions } from "@rspc/client/sse";

import type { Error as AppError, Procedures } from "../../bindings";

export const client = createClient<Procedures>({
  transport: httpTransport({
    url: "http://localhost:4000/rspc",
    subscriptions: subscriptions(),
  }),
});

function assert<T>(_t: T) {}

// inferProcedure*
type A1 = inferProcedureInput<Procedures["newstuff"]>;
assert<A1>(undefined as unknown as null);
type B1 = inferProcedureOutput<Procedures["newstuff"]>;
assert<B1>(undefined as unknown as string);
type C1 = inferProcedureError<Procedures["newstuff"]>;
assert<C1>(undefined as unknown as AppError);

type A2 = inferProcedureInput<Procedures["sendMsg"]>;
assert<A2>(undefined as unknown as string);
type B2 = inferProcedureOutput<Procedures["sendMsg"]>;
assert<B2>(undefined as unknown as string);

type A3 = inferProcedureInput<Procedures["validator"]>;
assert<A3>(undefined as unknown as { mail: string });
type B3 = inferProcedureOutput<Procedures["validator"]>;
assert<B3>(undefined as unknown as null);

// The client is typed from the same `Procedures` type
type D1 = Awaited<ReturnType<typeof client.newstuff.query>>;
assert<D1>(undefined as unknown as string);
type D2 = Parameters<typeof client.sendMsg.query>[0];
assert<D2>(undefined as unknown as string);
type D3 = Awaited<ReturnType<typeof client.sendMsg.query>>;
assert<D3>(undefined as unknown as string);
