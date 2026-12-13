"use client";

import { useQuery } from "@tanstack/react-query";
import { useRspc } from "../../src/rspc/client";
import styles from "../../styles/Home.module.css";

export function PrefetchedView() {
	const rspc = useRspc();

	const messageQuery = useQuery(
		rspc.sendMsg.queryOptions({ input: "Hello from RSC!" }),
	);
	const versionQuery = useQuery(rspc.newstuff.queryOptions());

	return (
		<div>
			<p className={styles.description}>
				{messageQuery.isLoading && "Loading message ..."}
				{messageQuery.data && `Prefetched sendMsg: ${messageQuery.data}`}
				{messageQuery.error?.message}
			</p>
			<p className={styles.description}>
				{versionQuery.isLoading && "Loading server value ..."}
				{versionQuery.data && `Prefetched newstuff: ${versionQuery.data}`}
				{versionQuery.error?.message}
			</p>
		</div>
	);
}
