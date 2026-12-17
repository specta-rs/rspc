import { createClient, httpTransport } from "@rspc/client";

import type { Procedures } from "./bindings.ts";

export async function run(url: string) {
  const client = createClient<Procedures>({
    transport: httpTransport({ url }),
  });

  const before = await client.todos.get.query(1);
  console.log("Before", before);
  if (before.id !== 1 || before.done !== false) {
    throw new Error("Expected todo 1 to be open");
  }

  await client.todos.complete.mutate(before.id);

  const after = await client.todos.get.query(before.id);
  console.log("After", after);
  if (after.id !== before.id || after.done !== true) {
    throw new Error("Expected todo 1 to be complete");
  }
}
