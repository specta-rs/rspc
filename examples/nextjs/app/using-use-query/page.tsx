"use client";

import { useQuery } from "@tanstack/react-query";
import { useRspc } from "../../src/rspc/client";
import styles from "../../styles/Home.module.css";

export default function UsingUseQueryPage() {
	const rspc = useRspc();

	// `queryOptions` builds the query key and query function for the `sendMsg` procedure.
	const { data, isLoading, error } = useQuery(
		rspc.sendMsg.queryOptions({ input: "Hello!" }),
	);

	return (
		<div className={styles.container}>
			<main className={styles.main}>
				<h1 className={styles.title}>
					<code>useQuery</code>
				</h1>
				<p className={styles.description}>
					{isLoading && "Loading data ..."}
					{data && `rspc says: ${data}`}
					{error?.message}
				</p>
			</main>
		</div>
	);
}
