import type { Metadata } from "next";
import type { ReactNode } from "react";
import "../styles/globals.css";
import { Providers } from "./providers";

export const metadata: Metadata = {
	title: "rspc Example with Next.js App Router",
	description: "rspc + @rspc/tanstack-query/react + TanStack Query v5 RSC prefetch",
};

export default function RootLayout({ children }: { children: ReactNode }) {
	return (
		<html lang="en">
			<body>
				<Providers>{children}</Providers>
			</body>
		</html>
	);
}
