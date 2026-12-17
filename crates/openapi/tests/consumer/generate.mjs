import { execFileSync } from "node:child_process";
import { copyFileSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";

import openapiTS, { astToString } from "openapi-typescript";

const baseUrl = process.argv[2];
const dir = mkdtempSync("fixture-");
try {
  const types = await openapiTS(new URL("/openapi.json", baseUrl));
  writeFileSync(`${dir}/schema.d.ts`, astToString(types));
  copyFileSync("client.ts", `${dir}/client.ts`);
  execFileSync(
    process.execPath,
    [
      "node_modules/typescript/bin/tsc",
      "--strict",
      "--module",
      "nodenext",
      "--target",
      "es2022",
      `${dir}/client.ts`,
    ],
    { stdio: "inherit" },
  );
  const { test } = await import(`./${dir}/client.js`);
  await test(baseUrl);
} finally {
  rmSync(dir, { recursive: true, force: true });
}
