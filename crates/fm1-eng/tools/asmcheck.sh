#!/bin/sh
# The encoder against llvm-mc: every line of `asmcheck` assembled by llvm-mc must give the same word.
cd "$(dirname "$0")/.."
MC=${LLVM_MC:-/opt/homebrew/opt/llvm/bin/llvm-mc}
./target/release/asmcheck | while IFS="$(printf '\t')" read -r text word; do
  enc=$(echo "$text" | $MC -triple=aarch64 -show-encoding 2>&1 | grep -o 'encoding: \[[^]]*\]' | sed "s/encoding: \[//; s/\]//; s/0x//g; s/,//g; s/ //g")
  set -- $enc
  got=$(echo "$enc" | sed "s/\(..\)\(..\)\(..\)\(..\)/\4\3\2\1/")
  if [ "$got" = "$word" ]; then echo "ok   $text"; else echo "DIFF $text: ours $word llvm $got"; fi
done
