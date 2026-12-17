"use client";
import { QueryClientProvider } from "@tanstack/react-query";
import { type ReactNode, useState } from "react";

import { RspcProvider } from "../src/rspc/client";
import { baseKey, createRspcClient, makeQueryClient } from "../src/rspc/shared";

export function Providers({ account, children }: { account: string; children: ReactNode }) {
  const [cache] = useState(makeQueryClient);
  const [client] = useState(() => createRspcClient({ url: "/rspc" }));
  return (
    <QueryClientProvider client={cache}>
      <RspcProvider client={client} baseKey={baseKey(account)}>
        {children}
      </RspcProvider>
    </QueryClientProvider>
  );
}
