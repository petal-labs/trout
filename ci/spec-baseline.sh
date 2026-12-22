#!/usr/bin/env bash
# Compare both the checked-in lock and the candidate sources with the approved tree.
set -euo pipefail
ref=${1:?pass the base commit}
project=examples/prefix_sums
lock=$project/trout.lock.spec
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
if git cat-file -e "$ref:$lock" 2>/dev/null; then
  git show "$ref:$lock" > "$scratch/approved.lock"
else
  # Bootstrap the first lock using only the base commit's compiler and sources.
  git archive "$ref" Cargo.toml Cargo.lock crates "$project" | tar -x -C "$scratch"
  (cd "$scratch" && cargo run --quiet --locked -p trout-cli -- spec lock \
    "$project/prefix.spec.tr" "$project/prefix.tr" -o approved.lock)
fi
cmp "$scratch/approved.lock" "$lock"
cargo run --quiet --locked -p trout-cli -- verify --json --lock-baseline "$scratch/approved.lock" \
  --manifest "$project/trout.toml"
