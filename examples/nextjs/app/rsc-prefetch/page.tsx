import { dehydrate, HydrationBoundary } from "@tanstack/react-query";
import { getQueryClient, getServerRspc } from "../../src/rspc/server";
import styles from "../../styles/Home.module.css";
import { PrefetchedView } from "./prefetched-view";

// Prefetch live data from the Rust server on every request rather than at static build time.
export const dynamic = "force-dynamic";

export default async function RscPrefetchPage() {
	const queryClient = getQueryClient();
	const rspc = getServerRspc();

	// Prefetch on the server into a request-scoped QueryClient, then dehydrate to the client.
	await Promise.all([
		queryClient.prefetchQuery(
			rspc.sendMsg.queryOptions({ input: "Hello from RSC!" }),
		),
		queryClient.prefetchQuery(rspc.newstuff.queryOptions()),
	]);

	return (
		<div className={styles.container}>
			<main className={styles.main}>
				<h1 className={styles.title}>
					<code>RSC Prefetch + HydrationBoundary</code>
				</h1>
				<HydrationBoundary state={dehydrate(queryClient)}>
					<PrefetchedView />
				</HydrationBoundary>
			</main>
		</div>
	);
}
