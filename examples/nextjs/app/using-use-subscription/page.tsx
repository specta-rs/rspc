"use client";
import { useSubscription } from "@rspc/tanstack-query/react";

import { useRspc } from "../../src/rspc/client";
import { Increment } from "../using-use-mutation/increment";

export default function LivePage() {
  const live = useSubscription(useRspc().changes, { input: null });
  return (
    <main>
      <h1>Live counter</h1>
      <p>
        {live.status} · {live.data ?? live.error?.message ?? "Waiting…"}
      </p>
      <Increment />
    </main>
  );
}
