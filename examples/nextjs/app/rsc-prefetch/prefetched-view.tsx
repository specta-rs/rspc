"use client";
import { useQuery } from "@tanstack/react-query";
import { useRspc } from "../../src/rspc/client";

export function PrefetchedView() {
	const { data, error } = useQuery(useRspc().counter.queryOptions());
	return (
		<p>
			{data
				? `${data[0]} counter = ${data[1]}`
				: (error?.message ?? "Loading…")}
		</p>
	);
}
