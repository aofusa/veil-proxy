#!/usr/bin/env bash
# B-689: apt のパッケージを入れる。GitHub のランナーに入っている第三者の apt ソース（packages.microsoft.com）が
# 数分間 403 を返すと `apt-get update` が終了コード 100 で失敗する。必要なパッケージは Ubuntu のアーカイブだけから
# 来るので、update を 3 回まで（15 秒おき）試し、それでも失敗したら警告だけ出して、取れた一覧のまま install へ進む。
# install の失敗は、そのままこのスクリプトの失敗にする（Ubuntu のアーカイブの一覧が無ければ apt が明確に失敗する）。
#
#   tools/release/apt-install.sh [-q] <package>...
#
#   -q  apt-get に -qq を渡す
set -euo pipefail

QUIET=()
if [ "${1:-}" = "-q" ]; then
  QUIET=(-qq)
  shift
fi
[ "$#" -gt 0 ] || { echo "usage: $0 [-q] <package>..." >&2; exit 2; }

SUDO=()
if [ "$(id -u)" != "0" ]; then
  SUDO=(sudo)
fi

ok=0
out=""
for attempt in 1 2 3; do
  if out="$("${SUDO[@]}" apt-get update "${QUIET[@]}" 2>&1)"; then
    ok=1
    printf '%s\n' "$out"
    break
  fi
  echo "apt-get update failed (attempt $attempt/3)" >&2
  [ "$attempt" -lt 3 ] && sleep 15
done

if [ "$ok" -ne 1 ]; then
  echo "::warning title=apt-get update::apt-get update reported errors (a third-party repository on the runner may be unavailable); continuing the install with the package lists that were fetched"
  printf '%s\n' "$out" | tail -n 15
fi

"${SUDO[@]}" apt-get install -y "${QUIET[@]}" "$@"
