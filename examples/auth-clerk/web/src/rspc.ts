import { createClient, httpTransport } from "@rspc/client";
import { createTanstackQueryUtils } from "@rspc/tanstack-query";
import { contextHeaders, type Procedures } from "./bindings";

export function createClerkRspc(url = "http://127.0.0.1:4001/rspc") {
	const client = createClient<Procedures>({
		// Required at compile time because procedures declare `ClerkSessionToken`.
		contextHeaders,
		transport: httpTransport({ url }),
	});
	const rspc = createTanstackQueryUtils(client);
	return { client, rspc };
}
