#!/usr/bin/env bash
# dev-check.yml（手動で回す 1 ジョブの確かめ。F-387）の中身。
#
# 入力は環境変数（IN_*）で受け取り、ここで検査してから cargo の引数にする。workflow の式（`${{ inputs.* }}`）を
# シェルの文へ直接展開しないための入口で、検査を通らない入力では cargo を 1 度も呼ばない。
#
#   dev-check.sh plan   入力を検査し、読むキャッシュの名前（main のジョブの id。使わないときは none）と
#                       ツールチェーンの版を `cache=<名前>`・`toolchain=<版>` の形で標準出力へ出す
#   dev-check.sh run    入力を検査してから、cargo を 1 種類だけ回す
#
# 入力（どれも環境変数）:
#   IN_COMMAND     test-lib | test-target | clippy | build | doc | quiche-lib
#                  quiche-lib は vendoring の quiche の lib の試験（tools/release/quiche-lib-test.sh。B-742）。
#                  feature は固定なので IN_FEATURES は空か full（workflow の既定）のまま、IN_NO_DEFAULT は false
#   IN_FEATURES    feature の並び（コンマ区切り。空 = 既定の feature）。`none` = feature を渡さない。手動実行は空の
#                  入力を既定値（full）に置き換えるので、空は渡せない。既定の feature だけなら `none`、feature なしなら
#                  `none` と IN_NO_DEFAULT=true
#   IN_NO_DEFAULT  true | false（--no-default-features）
#   IN_TARGET      test-target のときの試験ターゲット（tests/<名前>.rs）
#   IN_PACKAGE     crates/ の下のクレートの名前（空 = 本体。B-814）。test-lib と clippy で使う。IN_FEATURES はその
#                  クレートの feature になる（自分の feature を持つのは veil-proxy-kit だけで、ほかは `none`）。
#                  本体の feature の OS ごとの決まり（下の IN_OS）は掛けない。clippy はそのクレートだけを検査する
#                  （`--no-deps`。依存の本体は、その feature の組でビルドするだけ）
#   IN_FILTER      試験名の絞り込み（空白区切りで複数。空 = 全部）
#   IN_REPEAT      試験を繰り返す回数（1〜50。最初の失敗で止まる）
#   IN_OS          linux | macos | windows（回すランナーの OS。F-393）。macos・windows は IN_NO_DEFAULT=true が要り
#                  （既定の feature は Linux の io_uring 前提）、feature の語 `full` と quiche-lib は使えない
#   IN_TOOLCHAIN   Rust の版。stable か 1.NN か 1.NN.P（plan が `toolchain=<版>` の形でも出す）
#
# Windows の Git Bash と macOS の bash 3.2 でも動かす。bash 4 以降の機能を使わず、空になり得る配列は
# `${a[@]+"${a[@]}"}` の形で展開する（bash 4.4 より前は、set -u の下で空の配列の展開が失敗する）
set -euo pipefail

mode="${1:-}"
command="${IN_COMMAND:-test-lib}"
features="${IN_FEATURES:-}"
no_default="${IN_NO_DEFAULT:-false}"
target="${IN_TARGET:-}"
package="${IN_PACKAGE:-}"
filter="${IN_FILTER:-}"
repeat="${IN_REPEAT:-1}"
os="${IN_OS:-linux}"
toolchain="${IN_TOOLCHAIN:-stable}"

die() {
  echo "::error::dev-check: $*" >&2
  exit 2
}

# 検査の間だけ C ロケールにする。`[0-9]`・`[A-Za-z]` の範囲はロケールに依り、UTF-8 のロケールでは全角の数字などが
# 通ってしまう（回数の全角の「１」は検査を通った後、算術で 0 回になり、試験を 1 件も回さずに成功した）。
# cargo と試験には元のロケールを渡す（下の検査の後で戻す）
orig_lc_all_set="${LC_ALL+set}"
orig_lc_all="${LC_ALL-}"
LC_ALL=C

# 正規表現は変数に置く（`[[ =~ ]]` の右辺を引用符で囲むと文字どおりの比較になる）。どれも文字列の全体に当てるので、
# 改行・空白・シェルの記号を含む入力はここで落ちる
re_features='^[A-Za-z0-9_][A-Za-z0-9_-]*(,[A-Za-z0-9_][A-Za-z0-9_-]*)*$'
re_target='^[A-Za-z0-9_]+$'
re_filter='^[A-Za-z0-9_:]+( [A-Za-z0-9_:]+)*$'
re_repeat='^[0-9]{1,2}$'
re_toolchain='^(stable|1\.[0-9]{2,3}(\.[0-9]{1,2})?)$'

case "$mode" in
  plan | run) ;;
  *) die "usage: dev-check.sh plan|run" ;;
esac
case "$command" in
  test-lib | test-target | clippy | build | doc | quiche-lib) ;;
  *) die "command must be one of test-lib, test-target, clippy, build, doc, quiche-lib" ;;
esac
case "$no_default" in
  true | false) ;;
  *) die "no_default_features must be true or false" ;;
esac
case "$os" in
  linux | macos | windows) ;;
  *) die "os must be one of linux, macos, windows" ;;
esac
[[ "$toolchain" =~ $re_toolchain ]] || die "toolchain must be 'stable', 1.NN or 1.NN.P"
# 許す名前の表（crates/ の下のワークスペースのクレート）。値は `-p` の引数になるので、表に無いものは通さない
case "$package" in
  "") ;;
  -*) die "package must be a crate name, not an option" ;;
  veil-capi | veil-capi-core | veil-capi-helpers | veil-proxy-build | veil-proxy-kit | veil-proxy-macros | veil-python) ;;
  *) die "package must be one of veil-capi, veil-capi-core, veil-capi-helpers, veil-proxy-build, veil-proxy-kit, veil-proxy-macros, veil-python" ;;
esac
if [ -n "$package" ]; then
  case "$command" in
    test-lib | clippy) ;;
    *) die "package is only for the test-lib and clippy commands" ;;
  esac
fi
if [ "$os" != linux ]; then
  [ "$command" != quiche-lib ] || die "quiche-lib runs on linux only"
  if [ -z "$package" ] && [ "$no_default" != true ]; then
    die "the default features assume Linux; on $os set features=full-$os and no_default_features=true"
  fi
fi
if [ -n "$features" ] && ! [[ "$features" =~ $re_features ]]; then
  die "features must be a comma-separated list of feature names"
fi
# `full`（Linux 向けの組）は macOS・Windows では使わない。語の単位で見る（full-macos・full-windows は別の feature）
if [ "$os" != linux ] && [ -z "$package" ]; then
  case ",$features," in
    *,full,*)
      os_name=macOS
      [ "$os" = macos ] || os_name=Windows
      die "the 'full' feature set is for Linux; on $os_name use features=full-$os"
      ;;
  esac
fi
if [ "$features" = none ]; then
  features=""
fi
if [ -n "$package" ] && [ "$package" != veil-proxy-kit ] && [ -n "$features" ]; then
  die "$package has no features of its own; set features=none"
fi
if ! [[ "$repeat" =~ $re_repeat ]] || [ "$((10#$repeat))" -lt 1 ] || [ "$((10#$repeat))" -gt 50 ]; then
  die "repeat must be a number from 1 to 50"
fi
repeat="$((10#$repeat))"
if [ "$command" = test-target ]; then
  [[ "$target" =~ $re_target ]] || die "target must be the name of a test target (tests/<name>.rs)"
  [ -f "tests/$target.rs" ] || die "tests/$target.rs does not exist"
elif [ -n "$target" ]; then
  die "target is only for the test-target command"
fi
filters=()
if [ -n "$filter" ]; then
  case "$command" in
    test-lib | test-target | quiche-lib) ;;
    *) die "filter is only for the test commands" ;;
  esac
  [[ "$filter" =~ $re_filter ]] || die "filter must be test name fragments (letters, digits, '_', ':') separated by single spaces"
  read -r -a filters <<<"$filter"
fi
if [ "$repeat" -ne 1 ]; then
  case "$command" in
    test-lib | test-target | quiche-lib) ;;
    *) die "repeat is only for the test commands" ;;
  esac
fi

if [ "$command" = quiche-lib ]; then
  if [ "$no_default" = true ] || { [ -n "$features" ] && [ "$features" != full ]; }; then
    die "quiche-lib has a fixed feature set; leave features and no_default_features as they are"
  fi
fi

if [ -n "$orig_lc_all_set" ]; then
  LC_ALL="$orig_lc_all"
else
  unset LC_ALL
fi

pkg=()
lint_args=(-D warnings)
if [ -n "$package" ]; then
  pkg=(-p "$package")
  lint_args=(--no-deps -D warnings)
fi

feat=()
if [ "$no_default" = true ]; then
  feat+=(--no-default-features)
fi
if [ -n "$features" ]; then
  feat+=(--features "$features")
fi

# 読むキャッシュ = 同じ種類のビルドを main で回しているジョブの id（rust-cache の鍵の一部）。linux は ci.yml、
# macos・windows は bindings.yml の `bindings`。
# 保存はしない（workflow の側で save-if: false）。`none` はキャッシュを使わない（workflow が rust-cache の段階を飛ばす）
cache=test
case "$command" in
  clippy) cache=clippy ;;
  doc) cache=docs ;;
  # ci.yml の quiche-lib はキャッシュを持たない（リポジトリのキャッシュの上限。無しでも 1 分半ほど）
  quiche-lib) cache=none ;;
  *)
    if [[ ",$features" == *,mesh* ]]; then
      cache=mesh
    elif [ "$no_default" = true ]; then
      cache=feature-sets
    fi
    ;;
esac
if [ "$os" != linux ]; then
  cache=bindings
fi

if [ "$mode" = plan ]; then
  echo "dev-check: os=$os toolchain=$toolchain bash=$BASH_VERSION" >&2
  echo "dev-check: command=$command features=${features:-<default>} no_default_features=$no_default" \
    "package=${package:-<root>} target=${target:-<none>} filters=${#filters[@]} repeat=$repeat cache=$cache" >&2
  echo "cache=$cache"
  echo "toolchain=$toolchain"
  exit 0
fi

case "$command" in
  quiche-lib)
    exec tools/release/quiche-lib-test.sh test "$repeat" ${filters[@]+"${filters[@]}"}
    ;;
  build)
    exec cargo build ${feat[@]+"${feat[@]}"}
    ;;
  clippy)
    exec cargo clippy --all-targets ${pkg[@]+"${pkg[@]}"} ${feat[@]+"${feat[@]}"} -- "${lint_args[@]}"
    ;;
  doc)
    RUSTDOCFLAGS="-D warnings" exec cargo doc --no-deps ${feat[@]+"${feat[@]}"}
    ;;
  test-lib)
    sel=(--lib ${pkg[@]+"${pkg[@]}"})
    ;;
  test-target)
    sel=(--test "$target")
    ;;
esac

log="${RUNNER_TEMP:-${TMPDIR:-/tmp}}/dev-check.log"
cargo test "${sel[@]}" ${feat[@]+"${feat[@]}"} --no-run
# 絞り込みの語のどれかが 1 件にも当たらないまま、ほかの語の試験だけで緑にしない（綴りの違う語は、足した試験を
# 20 回回したつもりで 0 回になる）。語ごとに一覧を取り、当たる試験が無ければ止める
for f in ${filters[@]+"${filters[@]}"}; do
  n="$(cargo test "${sel[@]}" ${feat[@]+"${feat[@]}"} -- "$f" --list 2>/dev/null | grep -c ': test$' || true)"
  if [ "${n:-0}" -lt 1 ]; then
    die "filter '$f' matches no test"
  fi
  echo "dev-check: filter '$f' matches $n test(s)"
done
i=1
while [ "$i" -le "$repeat" ]; do
  echo "::group::dev-check: run $i of $repeat"
  if ! cargo test "${sel[@]}" ${feat[@]+"${feat[@]}"} -- ${filters[@]+"${filters[@]}"} 2>&1 | tee "$log"; then
    echo "::endgroup::"
    die "run $i of $repeat failed"
  fi
  echo "::endgroup::"
  # 絞り込みに当たる試験が 1 件も無いまま緑にしない
  grep -Eq 'test result: ok\. [1-9][0-9]* passed' "$log" || die "no test ran (run $i of $repeat)"
  i=$((i + 1))
done
echo "dev-check: $repeat of $repeat runs passed"
