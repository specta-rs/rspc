import { createTanstackQueryUtils } from "@rspc/tanstack-query";
import { cache } from "react";
import { createRspcClient, makeQueryClient } from "./shared";

// React `cache()` scopes one QueryClient and one rspc client to each server request
// so concurrent SSR renders never share cache entries or auth headers.
export const getQueryClient = cache(makeQueryClient);
export const getServerClient = cache(() => createRspcClient());
export const getServerRspc = cache(() =>
	createTanstackQueryUtils(getServerClient()),
);
