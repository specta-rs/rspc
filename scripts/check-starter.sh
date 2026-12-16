#!/usr/bin/env bash
set -euo pipefail

if [[ $# -gt 1 || ( $# -eq 1 && $1 != --keep && $1 != --registry ) ]]; then
    echo "Usage: $0 [--keep | --registry]" >&2
    exit 2
fi

root=$(cd "$(dirname "$0")/.." && pwd -P)
temp=$(cd "${TMPDIR:-/tmp}" && pwd -P)
if [[ "$temp/" == "$root/"* ]]; then
    echo "Set TMPDIR to a directory outside the checkout" >&2
    exit 1
fi

app=$(mktemp -d "$temp/rspc-starter.XXXXXXXX")
if [[ ${1:-} == --keep ]]; then
    echo "Keeping the app in $app"
else
    trap 'rm -rf "$app"' EXIT
fi
cd "$app"
cp -R "$root/examples/starter/." .

if [[ ${1:-} == --registry ]]; then
    pnpm install --no-frozen-lockfile
else
    # Match the tarball to the exact version in the copied manifest.
    pnpm --dir "$root/packages/client" pack --pack-destination "$app"
    version=$(node -p "require('./package.json').dependencies['@rspc/client']")
    pnpm add "@rspc/client@file:./rspc-client-$version.tgz"

    cat >> Cargo.toml <<PATCH

[patch.crates-io]
rspc = { path = "$root/rspc" }
rspc-axum = { path = "$root/integrations/axum" }
PATCH
fi

# Make a missing export fail even if the committed bindings were already current.
rm bindings.ts
cat > invalid-input.ts <<'TYPES'
import { createClient } from "@rspc/client";
import type { Procedures } from "./bindings.ts";

declare const client: ReturnType<typeof createClient<Procedures>>;
// @ts-expect-error Rust requires a numeric ID.
client.todos.get.query("1");
TYPES
pnpm dev
diff -u "$root/examples/starter/bindings.ts" bindings.ts
pnpm exec tsc --noEmit --module ESNext --moduleResolution bundler
