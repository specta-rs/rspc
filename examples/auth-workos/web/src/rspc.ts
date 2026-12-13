import { createClient, httpTransport } from "@rspc/client";
import { createTanstackQueryUtils } from "@rspc/tanstack-query";
import { contextHeaders, type Procedures } from "./bindings";

export function createWorkOsRspc(url = "http://127.0.0.1:4002/rspc") {
	const client = createClient<Procedures>({
		// Required at compile time because procedures declare `workosAuth` and `organization`.
		contextHeaders,
		transport: httpTransport({ url }),
	});
	const rspc = createTanstackQueryUtils(client);
	return { client, rspc };
}
