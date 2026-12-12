// TODO: Remove this in the future

import type { Procedures } from "../../../bindings";

function createProxy<T>(): { [K in keyof T]: () => T[K] } {
  return undefined as any;
}

const procedures = createProxy<Procedures>();

procedures.newstuff();

procedures.sendMsg();
