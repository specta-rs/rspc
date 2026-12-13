"use client";

import { useEffect, useState } from "react";
import { createRspcTransport } from "../../src/rspc/shared";
import styles from "../../styles/Home.module.css";

export default function UsingUseSubscriptionPage() {
	const [pings, setPings] = useState(0);

	useEffect(() => {
		// The example router only declares queries, so we subscribe over the transport directly.
		// For a subscription procedure `pings` you would write:
		//   const rspc = useRspc();
		//   const subscription = rspc.pings.subscribe(null, {
		//     onData: () => setPings((currentPings) => currentPings + 1),
		//   });
		const transport = createRspcTransport();
		const subscription = transport.subscription("pings", null, {
			onData: () => setPings((currentPings) => currentPings + 1),
		});
		return () => subscription.unsubscribe();
	}, []);

	return (
		<div className={styles.container}>
			<main className={styles.main}>
				<h1 className={styles.title}>
					<code>SSE Subscription</code>
				</h1>

				<p className={styles.description}>Pings received: {pings}</p>
			</main>
		</div>
	);
}
