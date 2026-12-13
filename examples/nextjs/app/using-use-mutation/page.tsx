"use client";

import { useMutation } from "@tanstack/react-query";
import type { FormEvent } from "react";
import { useRspcClient } from "../../src/rspc/client";
import styles from "../../styles/Home.module.css";

export default function UsingUseMutationPage() {
	const client = useRspcClient();

	// The example router only declares `sendMsg` as a query, so we call it through `useRspcClient()`.
	// For a mutation procedure you would write:
	//   const rspc = useRspc();
	//   useMutation(rspc.sendMsg.mutationOptions());
	const { mutate, data, isPending, error } = useMutation({
		mutationFn: (message: string) => client.sendMsg.query(message),
	});

	const handleSubmit = (event: FormEvent<HTMLFormElement>) => {
		event.preventDefault();
		const formData = new FormData(event.currentTarget);
		const message = String(formData.get("message") ?? "");
		mutate(message);
	};

	return (
		<div className={styles.container}>
			<main className={styles.main}>
				<h1 className={styles.title}>
					<code>useMutation</code>
				</h1>

				<form onSubmit={handleSubmit}>
					<input
						type="text"
						name="message"
						placeholder="Your message"
						defaultValue="Hello from the client!"
					/>
					<button type="submit">Submit</button>
				</form>

				<p className={styles.description}>
					{isPending && "Loading data ..."}
					{data && `Server received message: ${data}`}
					{error?.message}
				</p>
			</main>
		</div>
	);
}
