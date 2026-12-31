#!/bin/bash
# Formatting, clippy and tests for every workspace in this repo. `cargo test` in
# the root reaches only the delegate.
set -euo pipefail
cd "$(dirname "$0")/.."

for workspace in v1 v2 . ui; do
    manifest="$workspace/Cargo.toml"
    features=()
    # The contract leaves this feature off, so nothing else turns it on.
    [ "$workspace" = v2 ] && features=(--features delta-site-v2/client)
    echo "=== $manifest ==="
    cargo fmt --manifest-path "$manifest" --all --check
    cargo clippy --manifest-path "$manifest" --locked --workspace --all-targets "${features[@]}" -- -D warnings
    cargo test --manifest-path "$manifest" --locked --workspace "${features[@]}"
done
