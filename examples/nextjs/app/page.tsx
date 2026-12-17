import Link from "next/link";

import styles from "../styles/Home.module.css";

export default function HomePage() {
  return (
    <div className={styles.container}>
      <main className={styles.main}>
        <h1 className={styles.title}>
          Welcome to{" "}
          <a href="https://rspc.dev" target="_blank" rel="noreferrer">
            rspc
          </a>{" "}
          with{" "}
          <a href="https://nextjs.org" target="_blank" rel="noreferrer">
            Next.js App Router!
          </a>
        </h1>

        <div className={styles.grid}>
          <Link href="/rsc-prefetch" className={styles.card}>
            <h2>RSC Prefetch + Hydration &rarr;</h2>
          </Link>

          <Link href="/using-use-query" className={styles.card}>
            <h2>Using useQuery &rarr;</h2>
          </Link>

          <Link href="/using-use-mutation" className={styles.card}>
            <h2>Using useMutation &rarr;</h2>
          </Link>

          <Link href="/using-use-subscription" className={styles.card}>
            <h2>Using SSE Subscription &rarr;</h2>
          </Link>
        </div>
      </main>
    </div>
  );
}
