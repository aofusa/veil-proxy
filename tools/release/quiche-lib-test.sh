#!/usr/bin/env bash
# B-742: vendoring の quiche（third_party/quiche）の lib の試験を回す。ci.yml の quiche のジョブ・nightly・
# dev-check.yml（command=quiche-lib）が、同じこの台本を呼ぶ。third_party/quiche は workspace の外なので、ルートの
# `cargo test` はこの試験をビルドしない。
#
#   quiche-lib-test.sh                             prepare の後、全部の試験を 1 回回す
#   quiche-lib-test.sh prepare                     試験の入力を用意する（ルートの Cargo.lock の写し・試験の証明書）
#   quiche-lib-test.sh test [回数] [絞り込み...]   用意した入力で試験を回す（回数は 1〜50。最初の失敗で止まる）
#
# - Cargo.lock はルートのものを写す（製品と同じ依存の版で試す。third_party/quiche の lock は管理しない）
# - cargo は third_party/quiche の中から呼ぶ（ルートの .cargo/config.toml の [env] を効かせる。`--manifest-path` で
#   ルートから呼ぶと効かず、aws-lc-sys のリンクに失敗する）
# - 試験の証明書（秘密鍵を含む）はリポジトリに入れず、upstream の quiche のパッケージを SHA-256 で照合して取り出す
set -euo pipefail

# vendoring の元の版（third_party/quiche/README.veil.md の「由来」）と、そのパッケージの SHA-256。quiche を上げる
# ときは両方を書き直す
upstream_version=0.24.9
upstream_sha256=ba053386c3a3b16441cb8a34574f91a9178fd3d813c0639514fcd8e4f274a44b
certs=(cert.crt cert.key cert-big.crt rootca.crt)

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
crate_dir="$root/third_party/quiche"

die() {
  echo "::error::quiche-lib-test: $*" >&2
  exit 1
}

# 本体はサブシェル（`( )`）で回す。取得・照合・展開のどこで抜けても（`set -e` の途中の終了を含む）、EXIT の
# trap が一時ディレクトリを消す
prepare() (
  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' EXIT
  crate="$tmp/quiche-$upstream_version.crate"
  curl --proto '=https' --tlsv1.2 --fail --silent --show-error --location --retry 3 \
    --output "$crate" "https://static.crates.io/crates/quiche/quiche-$upstream_version.crate"
  # 照合に失敗したら、何も取り出さずに失敗する
  echo "$upstream_sha256  $crate" | sha256sum --check --status ||
    die "the checksum of quiche-$upstream_version.crate does not match"
  members=()
  for name in "${certs[@]}"; do
    members+=("quiche-$upstream_version/examples/$name")
  done
  tar -xzf "$crate" -C "$tmp" "${members[@]}"
  mkdir -p "$crate_dir/examples"
  for name in "${certs[@]}"; do
    cp "$tmp/quiche-$upstream_version/examples/$name" "$crate_dir/examples/$name"
  done
  cp "$root/Cargo.lock" "$crate_dir/Cargo.lock"
  echo "quiche-lib-test: prepared (certificates from quiche $upstream_version, Cargo.lock from the workspace)"
)

run_tests() {
  local repeat="${1:-1}" i log
  [ "$#" -gt 0 ] && shift
  local filters=("$@")
  # 数字は列挙する（`[0-9]` の範囲は UTF-8 のロケールで全角の数字も通し、回数が 0 になる）
  if ! [[ "$repeat" =~ ^[0123456789]{1,2}$ ]] || [ "$((10#$repeat))" -lt 1 ] || [ "$((10#$repeat))" -gt 50 ]; then
    die "repeat must be a number from 1 to 50"
  fi
  repeat="$((10#$repeat))"
  local args=(--lib --no-default-features --features aws-lc-sys)
  log="${RUNNER_TEMP:-${TMPDIR:-/tmp}}/quiche-lib-test.log"
  cd "$crate_dir"
  cargo test "${args[@]}" --no-run
  # 絞り込みの語のどれかが 1 件にも当たらないまま、ほかの語の試験だけで緑にしない（dev-check.sh と同じ）
  local f n
  for f in "${filters[@]}"; do
    n="$(cargo test "${args[@]}" -- "$f" --list 2>/dev/null | grep -c ': test$' || true)"
    if [ "${n:-0}" -lt 1 ]; then
      die "filter '$f' matches no test"
    fi
    echo "quiche-lib-test: filter '$f' matches $n test(s)"
  done
  i=1
  while [ "$i" -le "$repeat" ]; do
    echo "::group::quiche-lib-test: run $i of $repeat"
    if ! cargo test "${args[@]}" -- "${filters[@]}" 2>&1 | tee "$log"; then
      echo "::endgroup::"
      die "run $i of $repeat failed"
    fi
    echo "::endgroup::"
    # 走った試験が 1 件も無いまま緑にしない
    grep -E 'test result: ok\. [1-9][0-9]* passed' "$log" || die "no test ran (run $i of $repeat)"
    i=$((i + 1))
  done
  echo "quiche-lib-test: $repeat of $repeat runs passed"
}

case "${1:-all}" in
  all)
    prepare
    run_tests 1
    ;;
  prepare)
    prepare
    ;;
  test)
    shift
    run_tests "$@"
    ;;
  *)
    die "usage: quiche-lib-test.sh [prepare | test [repeat] [filter...]]"
    ;;
esac
