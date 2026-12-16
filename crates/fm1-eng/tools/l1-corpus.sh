#!/bin/sh
# L1 lockstep over a corpus: tools/l1-corpus.sh <dir of .fwsc packages> [guest ms, default 3000]
# One log per package in logs/l1-corpus.<name>.txt; its last line says SAME or DIVERGED.
set -e
cd "$(dirname "$0")/.."
DIR=${1:?usage: tools/l1-corpus.sh <dir of .fwsc packages> [guest ms]}
MS=${2:-3000}
mkdir -p logs
for p in "$DIR"/*.fwsc; do
  [ -f "$p" ] || continue
  fw=$(basename "$p" .fwsc)
  ./target/release/lockstep "$p" "$MS" 10000 100 > "logs/l1-corpus.$fw.txt" 2>&1 || true
  printf '%s: %s\n' "$fw" "$(tail -1 "logs/l1-corpus.$fw.txt")"
done
