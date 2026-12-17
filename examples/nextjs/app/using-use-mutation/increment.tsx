"use client";
import { useMutation, useQueryClient } from "@tanstack/react-query";

import { useRspc } from "../../src/rspc/client";

export function Increment() {
  const rpc = useRspc();
  const cache = useQueryClient();
  const write = useMutation(
    rpc.increment.mutationOptions({
      onSuccess: () => cache.invalidateQueries(rpc.counter.queryFilter()),
    }),
  );
  return (
    <>
      <button type="button" disabled={write.isPending} onClick={() => write.mutate()}>
        Increment
      </button>
      {write.error?.message}
    </>
  );
}
