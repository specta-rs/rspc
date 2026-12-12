import { NextPage } from "next";
import Head from "next/head";
import { useEffect, useState } from "react";
import { transport } from "../src/rspc";
import styles from "../styles/Home.module.css";

const UsingUseSubscription: NextPage = () => {
	const [pings, setPings] = useState(0);

	useEffect(() => {
		// The example router only declares queries, so we subscribe over the transport here.
		// For a subscription procedure `pings` you would write:
		//   const subscription = utils.pings.subscribe(null, {
		//     onData: () => setPings((currentPings) => currentPings + 1),
		//   });
		const subscription = transport.subscription("pings", null, {
			onData: () => setPings((currentPings) => currentPings + 1),
		});
		return () => subscription.unsubscribe();
	}, []);

	return (
		<div className={styles.container}>
			<Head>
				<title>Using useSubscription | RSPC Example with Next.js</title>
			</Head>

			<main className={styles.main}>
				<h1 className={styles.title}>
					<code>useSubscription</code>
				</h1>

				<p className={styles.description}>Pings received: {pings}</p>
			</main>
		</div>
	);
};

export default UsingUseSubscription;
