import { cookies } from "next/headers";
import Link from "next/link";
import type { ReactNode } from "react";

import { getAccount } from "../src/rspc/server";

import "../styles/globals.css";
import { Providers } from "./providers";

async function choose(form: FormData) {
  "use server";
  const jar = await cookies();
  const name = form.get("account");
  if (name === "blue" || name === "green")
    jar.set("demo", name, { httpOnly: true, sameSite: "lax", path: "/" });
  else jar.delete("demo");
}

export default async function RootLayout({ children }: { children: ReactNode }) {
  const account = await getAccount();
  return (
    <html lang="en">
      <body>
        <header>
          <Link href="/">rspc examples</Link>
          <form action={choose}>
            <strong>{account ?? "Signed out"}</strong>
            <button name="account" value="blue" type="submit">
              Use blue
            </button>
            <button name="account" value="green" type="submit">
              Use green
            </button>
            <button name="account" value="none" type="submit">
              Sign out
            </button>
          </form>
        </header>
        {account ? (
          <Providers key={account} account={account}>
            {children}
          </Providers>
        ) : (
          <main>
            <h1>Choose a demo account</h1>
            <p>Blue and green each have a separate counter.</p>
          </main>
        )}
      </body>
    </html>
  );
}
