# shellcheck shell=bash
# メッシュの控え（制御プレーンの応答）を取る台本の共有の関数。mesh-fixtures.sh（Istio）と linkerd-e2e.sh の fixtures が
# source する。控えは CI の成果物になり、リポジトリに入るので、渡す前に秘密が無い事を検査する。

# fx_warnings: プロキシのログ（標準入力）から、読まない欄・断った設定の行を、種類だけにして出す（資源の名前・版・
# アドレスは落とす）
fx_warnings() {
  grep -aE '\[(xds|sds|mesh|linkerd)\] .*(unsupported|ignoring|NACK|rejected|refused|outbound policy|inbound policy|cannot record)' \
    | sed -E -e 's/\x1b\[[0-9;]*m//g' \
      -e 's/^.*(\[(xds|sds|mesh|linkerd)\] )/\1/' \
      -e 's/ in "([^"\\]|\\.)*"//g' \
      -e 's/ and [0-9]+ more$//' \
      -e 's/\(version [^)]*\)/(version)/g' \
      -e 's/([0-9]{1,3}\.){3}[0-9]{1,3}([:_][0-9]+)?/<addr>/g' \
    | sort -u
}

# fx_publish <取った控えの置き場> <渡す先>: 置き場を検査してから、渡す先へ移す。検査に通らなければ、置き場を消して
# 失敗する（渡す先には何も置かない）。検査はファイルをバイト列として読むだけ
fx_publish() {
  local src="$1" dst="$2" bad="" hits pat d
  [ -d "$src" ] || { echo "  FAIL fixtures: nothing was recorded"; return 1; }
  [ -n "$(find "$src" -type f -name '*.pb' -print -quit)" ] || { echo "  FAIL fixtures: no responses were recorded"; rm -rf "$src"; return 1; }
  # 置いてよいのは、保存した応答（.pb）と警告の一覧だけ
  hits="$(find "$src" -mindepth 1 ! -type d ! \( -type f \( -name '*.pb' -o -name warnings.txt \) \))"
  [ -z "$hits" ] || bad="unexpected files: $hits"
  # SDS の応答（Secret の型）と Linkerd の identity の応答は、名前でも中身でも入らない
  hits="$(find "$src" -type f \( -name '*-Secret.pb' -o -name '*Certify*' \))"
  [ -z "$hits" ] || bad="$bad; secret responses: $hits"
  # 秘密鍵（PEM）・JWT の形のトークン（Kubernetes のサービスアカウントのトークンも）・Secret の型の資源
  for pat in 'PRIVATE KEY' 'eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.' 'transport_sockets\.tls\.v3\.Secret'; do
    hits="$(grep -rlaE -- "$pat" "$src")"
    [ -z "$hits" ] || bad="$bad; pattern '$pat' in: $hits"
  done
  if [ -n "$bad" ]; then
    echo "  FAIL secret check: $bad"
    rm -rf "$src"
    return 1
  fi
  echo "  ok   secret check: no private keys, tokens or Secret resources"
  # 前の控えの場面が残らないように、渡す先（<根>/<メッシュ>/<版>）を作り直す
  rm -rf "${dst:?}" && mkdir -p "$dst" && cp -R "$src/." "$dst/" || return 1
  rm -rf "$src"
  echo "== recorded fixtures (responses per type, bytes)"
  for d in "$dst"/*/; do
    echo "  $(basename "$d"): $(find "$d" -type f -name '*.pb' | sed -E 's|^.*/[0-9]+-||; s|\.pb$||' | sort | uniq -c | awk '{printf "%s=%s ", $2, $1}')bytes=$(cat "$d"*.pb | wc -c)"
  done
  echo "  total bytes: $(find "$dst" -type f -name '*.pb' -exec cat {} + | wc -c)"
  for d in "$dst"/*/; do
    [ -s "$d/warnings.txt" ] || continue
    echo "== warnings: $(basename "$d")"
    sed 's/^/  /' "$d/warnings.txt"
  done
}
