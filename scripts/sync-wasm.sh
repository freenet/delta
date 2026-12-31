#!/bin/bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"

echo "Building the site contracts and the delegate for wasm32..."
"$REPO_ROOT/scripts/build-wasm.sh" -p site-contract -p site-contract-v2 -p site-delegate

echo "Copying WASMs to committed location..."
for name in site_contract site_contract_v2 site_delegate; do
    cp "target/wasm32-unknown-unknown/release/$name.wasm" ui/public/contracts/
done

echo "Done."
echo ""
echo "WASM sizes:"
ls -la ui/public/contracts/*.wasm
