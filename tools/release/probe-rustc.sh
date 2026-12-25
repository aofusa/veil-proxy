#!/usr/bin/env bash
# probe（入れない）: 本体の試験のビルドのときだけ、型の大きさを target/type-sizes.txt へ出す
set -euo pipefail
a=" $* "
if [[ "$a" == *" --crate-name veil "* && "$a" == *" --test "* ]]; then
  root="$(cd "$(dirname "$0")/../.." && pwd)"
  RUSTC_BOOTSTRAP=1 "$@" -Zprint-type-sizes > >(grep -E '^print-type-size type: ' | grep -E 'wasm::(engine|resident|runner|exports|context|metering|instance_pool|integration)' | sed 's/^print-type-size type: //' | awk '{ if (match($0, /: [0-9]+ bytes/)) { n = substr($0, RSTART+2, RLENGTH-8) + 0; if (n >= 48) print } }' | sort -u > "$root/target/type-sizes.txt")
else
  exec "$@"
fi
