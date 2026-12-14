#!/bin/sh
# OS 固有のサンドボックス下での E2E（F-176 N7。VM 内で実行する）
# =================================================================
#
# 使い方（VM 内）: sh bsd-security-e2e-guest.sh <freebsd|openbsd|netbsd> <veil バイナリ> [single-file]
# ホストからは tools/qemu/bsd-security-e2e.sh <os> <arch>（= bsd-vm.sh <os> <arch> security-e2e）。
# 3 番目の引数 single-file（ホストからは環境変数 SEC_E2E_ONLY=single-file）で、1 つのファイルのルートの確認だけを回す。
# current-switch で、capability mode に入らない FreeBSD のリロードの確認（cur_switch_case）だけを回す。
#
# OS ごとのサンドボックス:
#   freebsd: capsicum の capability mode（F-123。dirfd + openat の静的配信）
#   openbsd: pledge + unveil（F-120 Phase 5）
#   netbsd : chroot + 特権降格（F-140。pledge/unveil 相当の API が無いため）
#
# 共通の確認:
#   - ルート / ネストした静的ファイルが 200 で返る
#   - パストラバーサルで静的ルートの外のファイルが漏れない
#   - panic しない
#   - SIGHUP で証明書をリロードできる（[tls] auto_reload。サンドボックス下でも新しい証明書を読める）
#   - netbsd: ワーカーが root 以外の利用者で動く
#   - root で起動して降格する構成でも 443 番を開ける（リスナーは降格の前に bind する。B-507）
#   - 静的配信のキャッシュがディスクの変更に追従する（F-272 の監視。差し替え・起動後に作ったディレクトリ）
#   - freebsd: capability mode 下でも接続ブローカー経由で上流へプロキシできる（F-182。TCP・ホスト名・
#     UDS・upstream グループ + ヘルスチェック）。許可リスト外の上流を足すリロードは拒否し、ブローカーが
#     死んだら本体も終了コード 1 で終わる
#   - freebsd: capability mode 下でも SIGHUP で設定を読み直せる（F-178）。cap_enter 後に動かない
#     変更（未登録の静的ルート・プロキシ）は拒否して前の設定を保つ。アクセスログを mv して
#     SIGHUP すると同じパスで開き直す
#   - freebsd: capability mode 下でも [logging] のファイル（日付の付いた名前）へ書ける。日付が変わったときの
#     ファイルを作るため、ログのディレクトリの fd を cap_enter 前に登録する（B-344）
#   - openbsd（unveil）・freebsd（capability mode）: 1 つのファイルを配るルート（path がファイル）。サンドボックスが
#     読めるようにするのはファイルのあるディレクトリ（B-621。以前の unveil はファイルだけ）: 配る・SIGHUP の後も配る
#     （同じディレクトリの 1 つのファイルのルートを足したリロードが通る）・名前を同じディレクトリの別のファイルへ
#     付け替えるとそちらを配る・ディレクトリの外へ付け替えると 404 で、中へ戻すと戻る・ディレクトリの中を指す絶対リンク
#     （ディレクトリの実体のパスで始まるもの）も配り、そのままの SIGHUP も通る・裸の名前（作業ディレクトリの下の
#     bare.txt）の 1 つのファイルのルートを含むリロードも通る（B-621 の 3 回目）
#   - openbsd・freebsd: 1 つのファイルのルートの名前がディレクトリの外を指したままの SIGHUP は断られる（unveil は起動と
#     同じメッセージ。capability mode は「それを含む起動時のディレクトリの外へ出る。再起動で反映」の断り。B-621 の 4〜6 回目）
#   - freebsd（capability mode に入らない。enable_capsicum だけ）: 起動の後に current を付け替え、付け替えた先にだけある
#     ファイルのルートを足すリロードが通り、current の下のメモリのファイルと事前圧縮の兄弟は新しいリリースになる。起動時
#     のリリースを消した後のリロードも通る（B-621 の 5 回目）
#   - freebsd（www へ降格した capability mode）: 読めず検索だけ許すディレクトリ（0711）の下のルートを足すリロードが通り、
#     そのルートと中の相対リンクを配り、中の絶対リンクは 404（実体のパスが分からないので前置きが無い）。名前が絶対リンクの
#     1 つのファイルのルート・起動時のディレクトリより上へ出る相対リンクの 1 つのファイルのルートを足すリロードは、どちらも
#     「たどれない」の断り（外へ出る断りの代わり）で断られる。再起動の後は絶対リンクも配る（B-621 の 5〜7 回目）
#   - freebsd（capability mode）: リロードで足したルートの path の途中のリンク（www/cur -> rel/7）の先の中を指す絶対リンク
#     （実体のパスで書いたもの）も配る（B-621 の 4 回目）。SIGHUP の成否はログの成功・失敗の行の数で見る（hup_check）
set -u
OS="${1:?os}"; BIN="${2:?veil binary}"
ONLY="${3:-}"
case "$ONLY" in
  ""|single-file|current-switch) ;;
  *) echo "unknown case filter: $ONLY (single-file or current-switch)"; exit 2 ;;
esac
PORT="${VEIL_PORT:-9443}"
WORK="${WORK:-/var/tmp/veil-sec-e2e}"
SECRET="/var/tmp/veil-sec-e2e-secret.txt"

pkill -x veil 2>/dev/null; sleep 1
rm -rf "$WORK"; mkdir -p "$WORK"
echo "SECRET-must-not-leak" > "$SECRET"

case "$OS" in
  netbsd)
    # chroot 後も、chroot 前の（起動時の）読み込みでも同じパスで解決できるよう、
    # 実体を chroot 内に置き、chroot 外の同じパスにはシンボリックリンクを張る。
    CH="$WORK/chroot"
    DATA="/veil-sec-e2e"
    mkdir -p "$CH$DATA/www/sub"
    rm -f "$DATA"; ln -s "$CH$DATA" "$DATA"
    # chroot の外に張ったリンクは、どの終わり方でも消す（B-621 の 3 回目。single-file だけを回したときも残さない）
    trap 'rm -f "$DATA"' EXIT
    trap 'exit 130' INT TERM HUP
    USER_NAME=nobody
    GROUP_NAME=$(id -gn nobody 2>/dev/null || echo nogroup)
    SEC="chroot_dir = \"$CH\"
drop_privileges_user = \"$USER_NAME\"
drop_privileges_group = \"$GROUP_NAME\""
    ;;
  openbsd)
    DATA="$WORK/data"; mkdir -p "$DATA/www/sub"
    SEC="enable_unveil = true
enable_pledge = true"
    ;;
  freebsd)
    DATA="$WORK/data"; mkdir -p "$DATA/www/sub"
    SEC="enable_capsicum = true
capsicum_capability_mode = true"
    ;;
  *) echo "unknown os: $OS"; exit 2 ;;
esac

echo "sec-root-ok" > "$DATA/www/index.html"
echo "sec-nested-ok" > "$DATA/www/sub/nested.html"
# 拡張を明示して X.509 v3 にする（OpenBSD の LibreSSL は拡張なしの `req -x509` で v1 を作り、
# rustls が UnsupportedCertVersion で拒否する）。
mkcert() {
  cat > "$DATA/req.cnf" <<REQ
[req]
distinguished_name = dn
x509_extensions = v3
prompt = no
[dn]
CN = localhost-$1
[v3]
subjectAltName = DNS:localhost
basicConstraints = CA:FALSE
REQ
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -config "$DATA/req.cnf" \
    -keyout "$DATA/key.pem.new" -out "$DATA/cert.pem.new" -days 3 >/dev/null 2>&1
  chmod 644 "$DATA/key.pem.new" "$DATA/cert.pem.new"
  mv "$DATA/key.pem.new" "$DATA/key.pem"; mv "$DATA/cert.pem.new" "$DATA/cert.pem"
}
mkcert 1

# F-178: FreeBSD はアクセスログも出す（capability mode 下の開き直しを確かめる）
ACCESS_LOG=""
if [ "$OS" = "freebsd" ]; then
  mkdir -p "$WORK/logs" "$DATA/other"
  echo "sec-other" > "$DATA/other/index.html"
  ACCESS_LOG="[access_log]
enabled = true
format = \"text\"
file_path = \"$WORK/logs/access.log\"
flush_interval_ms = 200"
fi

# 設定を書く（rename で置き換える。$1 = 先頭に足すルート）
write_cfg() {
  cat > "$WORK/veil.toml.new" <<CFG
[server]
listen = "127.0.0.1:$PORT"
threads = 2
${SERVER_EXTRA:-}
[tls]
cert_path = "$DATA/cert.pem"
key_path = "$DATA/key.pem"
# 証明書リロードは auto_reload の TLS リロードスレッド経由（SIGHUP で即時）。capsicum の
# capability mode でも、証明書は cap_enter 前に開いた dirfd 経由で読める（F-136。
# 設定ファイルの再読込も同じ仕組み。F-178）。
auto_reload = true
reload_interval_secs = 3600
[security]
$SEC
[logging]
level = "info"
${LOGGING_EXTRA:-}
$ACCESS_LOG
$1
[[route]]
[route.conditions]
host = "localhost"
path = "/*"
[route.action]
type = "File"
path = "$DATA/www"
index = "index.html"
[route.open_file_cache]
enabled = true
valid_duration_secs = 300
watch = true
[route.static_file_cache]
enabled = true
valid_duration_secs = 300
watch = true
CFG
  mv "$WORK/veil.toml.new" "$WORK/veil.toml"
}
# SIGHUP を送り、そのリロードの結果を待つ（B-621 の 4 回目）。送る前の成功・失敗の行の数を控え、どちらかが増えるまで
# 最大 20 秒待つ。成功の行が増え、失敗の行が増えていなければ 0（決まった秒数だけ待つと、遅いリロードを見逃し、
# 断られたリロードを前の設定のままの応答で見落とす）。hup_check <pid> <ログ>
hup_check() {
  hup_ok=$(grep -c 'Configuration reloaded successfully' "$2"); hup_ng=$(grep -c 'Failed to reload configuration' "$2")
  kill -HUP "$1"
  for hup_i in $(seq 1 20); do
    sleep 1
    hup_ok2=$(grep -c 'Configuration reloaded successfully' "$2"); hup_ng2=$(grep -c 'Failed to reload configuration' "$2")
    [ "$hup_ok2" != "$hup_ok" ] || [ "$hup_ng2" != "$hup_ng" ] && break
  done
  # 成功の行の後に同じリロードの失敗が続かないことも見る（1 秒置いて数え直す）
  sleep 1
  hup_ng2=$(grep -c 'Failed to reload configuration' "$2")
  [ "$hup_ok2" -gt "$hup_ok" ] && [ "$hup_ng2" = "$hup_ng" ]
}
# hup_check の逆: 失敗の行が増え、成功の行が増えていなければ 0（断られるはずのリロード）。hup_refused <pid> <ログ>
hup_refused() {
  hup_ok=$(grep -c 'Configuration reloaded successfully' "$2"); hup_ng=$(grep -c 'Failed to reload configuration' "$2")
  kill -HUP "$1"
  for hup_i in $(seq 1 20); do
    sleep 1
    hup_ok2=$(grep -c 'Configuration reloaded successfully' "$2"); hup_ng2=$(grep -c 'Failed to reload configuration' "$2")
    [ "$hup_ok2" != "$hup_ok" ] || [ "$hup_ng2" != "$hup_ng" ] && break
  done
  sleep 1
  hup_ok2=$(grep -c 'Configuration reloaded successfully' "$2")
  [ "$hup_ng2" -gt "$hup_ng" ] && [ "$hup_ok2" = "$hup_ok" ]
}
# B-621: 1 つのファイルを sendfile で配るルート（openbsd の unveil・freebsd の capability mode）。サンドボックスが
# 読めるようにするのはファイルのあるディレクトリ（0.12.0 から。以前の unveil はファイルだけ。capability mode では
# そのディレクトリの fd を開かなかった）。名前は要求のたびにそのディレクトリの下で開く。キャッシュと監視は有効
# （有効期限は 300 秒なので、付け替えを追うのは監視）。外へ出る先（www/sf-out.txt）は別のルートの下でサンドボックス
# からは読めるので、404 は封じ込めが返したもの
single_file_case() {
  SF="$DATA/single"; rm -rf "$SF"; mkdir -p "$SF"
  echo "sf-v1" > "$SF/robots.txt"; echo "sf-alt" > "$SF/alt.txt"
  echo "sf-v2" > "$SF/v2.txt"; echo "sf-v3" > "$SF/v3.txt"
  echo "sf-outside" > "$DATA/www/sf-out.txt"
  # 裸の名前のルート（veil は $WORK で動かすので、bare.txt は作業ディレクトリの下）
  echo "sf-bare" > "$WORK/bare.txt"
  # ディレクトリの実体のパス（ルートの中を指す絶対リンクはこれで始める）
  SFC=$(cd "$SF" && pwd -P)
  sf_route() { # sf_route <要求のパス> <ファイル>
    printf '[[route]]\n[route.conditions]\nhost = "localhost"\npath = "%s"\n[route.action]\ntype = "File"\npath = "%s"\n[route.open_file_cache]\nenabled = true\nvalid_duration_secs = 300\nwatch = true\n[route.static_file_cache]\nenabled = true\nvalid_duration_secs = 300\nwatch = true\n' "$1" "$2"
  }
  # 名前を付け替える（ln -s で作ったリンクを名前の差し替えで原子的に置く）
  sf_point() { rm -f "$SF/robots.lnk"; ln -s "$1" "$SF/robots.lnk" && mv -f "$SF/robots.lnk" "$SF/robots.txt"; }
  sf_get() { # sf_get <要求のパス> -> http のコード（本文は r_sf.txt）
    c=$(curl -sk -o r_sf.txt -w '%{http_code}' "https://localhost:$PORT$1" 2>/dev/null); [ -n "$c" ] || c=000; echo "$c"
  }
  sf_wait() { # sf_wait <要求のパス> <コード> <本文|-> : 10 秒待つ。外の先の中身を返したら落とす
    for i in $(seq 1 10); do
      c=$(sf_get "$1"); b=$(cat r_sf.txt 2>/dev/null)
      case "$b" in *sf-outside*) echo "FAIL: single-file route served a file outside its directory ($1)"; ok=0; return 1 ;; esac
      if [ "$c" = "$2" ] && { [ "$3" = "-" ] || [ "$b" = "$3" ]; }; then return 0; fi
      sleep 1
    done
    echo "  last: http=$c body=[$b]"; return 1
  }
  write_cfg "$(sf_route /robots.txt "$SF/robots.txt")
$(sf_route /bare.txt bare.txt)"
  cd "$WORK"
  env RUST_BACKTRACE=1 "$BIN" --config "$WORK/veil.toml" > "$WORK/veil-sf.log" 2>&1 &
  SFPID=$!
  for i in $(seq 1 60); do curl -sk -o /dev/null "https://localhost:$PORT/" && break; sleep 1; done
  case "$OS" in
    freebsd) grep -q 'entered capability mode' "$WORK/veil-sf.log" || { echo "FAIL: single-file: capability mode was not entered"; ok=0; } ;;
    openbsd) grep -q 'unveil: locked' "$WORK/veil-sf.log" || { echo "FAIL: single-file: unveil was not locked"; ok=0; } ;;
  esac
  # (i) 配る
  if sf_wait /robots.txt 200 sf-v1; then echo "SINGLE-FILE serve=ok"; else echo "FAIL: single-file route was not served"; ok=0; fi
  if sf_wait /bare.txt 200 sf-bare; then echo "SINGLE-FILE bare=ok"; else echo "FAIL: single-file route with a bare relative name was not served"; ok=0; fi
  # (ii) SIGHUP の後も配る。同じディレクトリの 1 つのファイルのルート（/alt.txt）を足したリロードが通ったことを /alt.txt で
  # 見る（断られたリロードは前の設定のままなので、/robots.txt だけでは区別できない）
  write_cfg "$(sf_route /robots.txt "$SF/robots.txt")
$(sf_route /alt.txt "$SF/alt.txt")
$(sf_route /bare.txt bare.txt)"
  hup_check "$SFPID" "$WORK/veil-sf.log" || { echo "FAIL: single-file: the reload did not succeed"; grep 'Failed to reload configuration' "$WORK/veil-sf.log" | tail -2; ok=0; }
  if sf_wait /alt.txt 200 sf-alt && sf_wait /robots.txt 200 sf-v1 && sf_wait /bare.txt 200 sf-bare; then
    echo "SINGLE-FILE reload=ok"
  else
    echo "FAIL: single-file route after SIGHUP"; ok=0
  fi
  # (iii) 名前を同じディレクトリの別のファイルへ付け替える
  sf_point v2.txt
  if sf_wait /robots.txt 200 sf-v2; then echo "SINGLE-FILE sibling=ok"; else echo "FAIL: single-file route did not follow a link to a sibling"; ok=0; fi
  # (iv) ディレクトリの外へ付け替えると 404、中へ戻すと戻る
  sf_point ../www/sf-out.txt
  if sf_wait /robots.txt 404 -; then echo "SINGLE-FILE outside=404"; else echo "FAIL: single-file route did not answer 404 for a link leaving its directory"; ok=0; fi
  # 外を指したままの SIGHUP は断られ、動いている設定のまま 404。unveil（OpenBSD）は起動と同じ 1 つのファイルのルートの
  # メッセージ。capability mode（FreeBSD）は外を開けず先の種類も分からないので、capability mode の断り（確かめた起動時の
  # ディレクトリの外へ出る。再起動で反映）を検証で出す（B-621 の 4〜6 回目）
  case "$OS" in
    freebsd) sf_msg='the static directory opened at startup that contains it' ;;
    *) sf_msg='outside the directory that holds it' ;;
  esac
  sf_lv=$(grep -c "$sf_msg" "$WORK/veil-sf.log")
  if hup_refused "$SFPID" "$WORK/veil-sf.log" && [ "$(grep -c "$sf_msg" "$WORK/veil-sf.log")" -gt "$sf_lv" ] && sf_wait /robots.txt 404 -; then
    echo "SINGLE-FILE outside-reload=refused"
  else
    echo "FAIL: single-file route: the reload with a link leaving its directory was not refused with the expected message ($sf_msg)"; grep 'Failed to reload configuration' "$WORK/veil-sf.log" | tail -2; ok=0
  fi
  sf_point v3.txt
  if sf_wait /robots.txt 200 sf-v3; then echo "SINGLE-FILE back=ok"; else echo "FAIL: single-file route did not recover after the link pointed inside again"; ok=0; fi
  # (v) ディレクトリの中を指す絶対リンク（実体のパスで始まる）も配る（capability mode の中でも。B-621 の 3 回目）。
  # 設定を変えない SIGHUP も通る（読み込みの検査がそのリンクを確かめられる）
  sf_point "$SFC/v2.txt"
  if sf_wait /robots.txt 200 sf-v2; then echo "SINGLE-FILE absolute=ok"; else echo "FAIL: single-file route did not follow an absolute link inside its directory"; ok=0; fi
  if hup_check "$SFPID" "$WORK/veil-sf.log" && sf_wait /robots.txt 200 sf-v2; then
    echo "SINGLE-FILE absolute-reload=ok"
  else
    echo "FAIL: single-file route with an absolute link: the reload was rejected or the route stopped serving"; grep 'Failed to reload configuration' "$WORK/veil-sf.log" | tail -2; ok=0
  fi
  kill "$SFPID" 2>/dev/null; sleep 1
  grep -q 'panicked at' "$WORK/veil-sf.log" && { echo "FAIL: panic (single-file)"; grep -A5 'panicked at' "$WORK/veil-sf.log"; ok=0; }
  rm -f "$DATA/www/sf-out.txt" "$WORK/bare.txt"
  write_cfg ""
}

# B-621 の 5 回目: capability mode に入らない FreeBSD（enable_capsicum だけ）のリロードは、起動と同じくパスでファイルを
# 確かめ・読む。起動の後に current を付け替え、付け替えた先にだけあるファイルの 1 つのファイルのルートを足すリロードは
# 通り、current の下の mode = "memory" のファイルとその事前圧縮の兄弟は新しいリリースの中身になる。起動時のリリースを
# 消した後の（設定を変えない）リロードも通る（4 回目までは起動時に開いたディレクトリの表から答え、足したルートを
# ENOENT で断り続け、メモリのファイルを前のリリースから読み直した）。標準の試験
# b621_a_reload_after_switching_current_reads_the_new_release と同じ手順
cur_switch_case() {
  CS="$DATA/cs"; rm -rf "$CS"
  for n in 5 6; do
    mkdir -p "$CS/rel/$n"
    echo "robots-$n" > "$CS/rel/$n/robots.txt"
    echo "maint-$n" > "$CS/rel/$n/maint.html"
    # 兄弟は元のファイルより後に書く（古い兄弟は使わない）
    echo "maint-$n-br" > "$CS/rel/$n/maint.html.br"
  done
  echo "humans-6" > "$CS/rel/6/humans.txt"
  ln -sfn rel/5 "$CS/current"
  cs_routes() { # cs_routes <0|1: /humans.txt のルートを足すか>
    printf '[[route]]\n[route.conditions]\nhost = "localhost"\npath = "/robots.txt"\n[route.action]\ntype = "File"\npath = "%s"\n' "$CS/current/robots.txt"
    printf '[[route]]\n[route.conditions]\nhost = "localhost"\npath = "/maint.html"\n[route.action]\ntype = "File"\npath = "%s"\nmode = "memory"\nprecompressed = ["br"]\n' "$CS/current/maint.html"
    if [ "$1" = "1" ]; then
      printf '[[route]]\n[route.conditions]\nhost = "localhost"\npath = "/humans.txt"\n[route.action]\ntype = "File"\npath = "%s"\n' "$CS/current/humans.txt"
    fi
  }
  cs_expect() { # cs_expect <段> <要求のパス> <本文> [br]: 200・本文・Content-Encoding（br を頼んだときだけ br）を見る
    if [ "${4:-}" = "br" ]; then
      c=$(curl -sk -D r_cs.hdr -o r_cs.txt -w '%{http_code}' -H 'Accept-Encoding: br' "https://localhost:$PORT$2" 2>/dev/null)
    else
      c=$(curl -sk -D r_cs.hdr -o r_cs.txt -w '%{http_code}' "https://localhost:$PORT$2" 2>/dev/null)
    fi
    b=$(cat r_cs.txt 2>/dev/null)
    enc=$(tr -d '\r' < r_cs.hdr 2>/dev/null | awk -F': *' 'tolower($1) == "content-encoding" { print $2 }')
    if [ "$c" = "200" ] && [ "$b" = "$3" ] && [ "$enc" = "${4:-}" ]; then return 0; fi
    echo "FAIL: current switch ($1): $2${4:+ ($4)} returned http=$c body=[$b] encoding=[$enc], want 200 [$3]"; ok=0; return 1
  }
  cs_check() { # cs_check <段> <リリース> <0|1: /humans.txt も見るか>
    cs_ok=1
    cs_expect "$1" /robots.txt "robots-$2" || cs_ok=0
    cs_expect "$1" /maint.html "maint-$2" || cs_ok=0
    cs_expect "$1" /maint.html "maint-$2-br" br || cs_ok=0
    if [ "$3" = "1" ]; then cs_expect "$1" /humans.txt humans-6 || cs_ok=0; fi
    [ "$cs_ok" = "1" ] && echo "CURRENT-SWITCH $1=ok"
  }
  cs_sec="$SEC"; SEC="enable_capsicum = true"
  write_cfg "$(cs_routes 0)"
  cd "$WORK"
  env RUST_BACKTRACE=1 "$BIN" --config "$WORK/veil.toml" > "$WORK/veil-cs.log" 2>&1 &
  CSPID=$!
  for i in $(seq 1 60); do curl -sk -o /dev/null "https://localhost:$PORT/" && break; sleep 1; done
  grep -q 'entered capability mode' "$WORK/veil-cs.log" && { echo "FAIL: current switch: entered capability mode (the case is for a process outside it)"; ok=0; }
  cs_check startup 5 0
  # current を付け替え、付け替えた先にだけあるファイルのルートを足してリロードする
  ln -sfn rel/6 "$CS/current"
  write_cfg "$(cs_routes 1)"
  if hup_check "$CSPID" "$WORK/veil-cs.log"; then
    cs_check switched 6 1
  else
    echo "FAIL: current switch: the reload after switching current and adding a route was not accepted"; grep 'Failed to reload configuration' "$WORK/veil-cs.log" | tail -2; ok=0
  fi
  # 起動時のリリースを消しても、設定を変えないリロードは通る
  rm -rf "$CS/rel/5"
  if hup_check "$CSPID" "$WORK/veil-cs.log"; then
    cs_check startup-release-removed 6 1
  else
    echo "FAIL: current switch: the reload after removing the startup release was not accepted"; grep 'Failed to reload configuration' "$WORK/veil-cs.log" | tail -2; ok=0
  fi
  kill "$CSPID" 2>/dev/null; sleep 1
  grep -q 'panicked at' "$WORK/veil-cs.log" && { echo "FAIL: panic (current switch)"; grep -A5 'panicked at' "$WORK/veil-cs.log"; ok=0; }
  SEC="$cs_sec"
  rm -rf "$CS"
  write_cfg ""
}

if [ "$ONLY" = "current-switch" ]; then
  ok=1
  case "$OS" in
    freebsd) cur_switch_case ;;
    *) echo "current-switch: not run on $OS (the case is for FreeBSD outside capability mode)" ;;
  esac
  if [ "$ok" = "1" ]; then echo "SECURITY_E2E=PASS (current-switch)"; exit 0; fi
  echo "SECURITY_E2E=FAIL (current-switch)"; tail -20 "$WORK/veil-cs.log" 2>/dev/null; exit 1
fi

if [ "$ONLY" = "single-file" ]; then
  ok=1
  case "$OS" in
    openbsd|freebsd) single_file_case ;;
    *) echo "single-file: not run on $OS (the case is for unveil and capability mode)" ;;
  esac
  if [ "$ok" = "1" ]; then echo "SECURITY_E2E=PASS (single-file)"; exit 0; fi
  echo "SECURITY_E2E=FAIL (single-file)"; tail -20 "$WORK/veil-sf.log" 2>/dev/null; exit 1
fi

write_cfg ""

cd "$WORK"
env RUST_BACKTRACE=1 "$BIN" --config "$WORK/veil.toml" > "$WORK/veil.log" 2>&1 &
PID=$!
up=0
for i in $(seq 1 60); do
  if curl -sk -o /dev/null "https://localhost:$PORT/"; then up=1; break; fi
  sleep 1
done
fp() { openssl s_client -connect "127.0.0.1:$PORT" -servername localhost </dev/null 2>/dev/null \
  | openssl x509 -noout -subject 2>/dev/null; }

ok=1
[ "$up" = "1" ] || { echo "FAIL: veil did not come up"; tail -30 "$WORK/veil.log"; ok=0; }
root_code=$(curl -sk -o r_root.txt -w '%{http_code}' "https://localhost:$PORT/" || echo 000)
nest_code=$(curl -sk -o r_nest.txt -w '%{http_code}' "https://localhost:$PORT/sub/nested.html" || echo 000)
trav_code=$(curl -sk --path-as-is -o r_trav.txt -w '%{http_code}' \
  "https://localhost:$PORT/../../../../var/tmp/veil-sec-e2e-secret.txt" || echo 000)
echo "ROOT   http=$root_code body=[$(cat r_root.txt 2>/dev/null)]"
echo "NESTED http=$nest_code body=[$(cat r_nest.txt 2>/dev/null)]"
echo "TRAV   http=$trav_code"
[ "$root_code" = "200" ] && grep -q sec-root-ok r_root.txt || { echo "FAIL: root serving"; ok=0; }
[ "$nest_code" = "200" ] && grep -q sec-nested-ok r_nest.txt || { echo "FAIL: nested serving"; ok=0; }
grep -q SECRET r_trav.txt 2>/dev/null && { echo "FAIL: traversal leaked the secret"; ok=0; }

# F-272: サンドボックスの下でもキャッシュがディスクの変更に追従する（Linux 以外は kqueue の監視スレッド。
# 有効期間は 300 秒なので、通知が無ければ古い内容のまま）。起動後に作ったディレクトリも監視に入る。
wfetch() { curl -sk "https://localhost:$PORT/$1" 2>/dev/null; }
wwait() { # wwait <path> <want>
  for i in $(seq 1 10); do [ "$(wfetch "$1")" = "$2" ] && return 0; sleep 1; done; return 1
}
wfetch sub/nested.html >/dev/null; wfetch sub/nested.html >/dev/null
echo "sec-nested-NEW" > "$DATA/www/sub/nested.new"; mv "$DATA/www/sub/nested.new" "$DATA/www/sub/nested.html"
if wwait sub/nested.html sec-nested-NEW; then echo "WATCH replace=ok"; else echo "FAIL: cache did not follow a replaced file ($(wfetch sub/nested.html))"; ok=0; fi
mkdir -p "$DATA/www/late"; echo "late-1" > "$DATA/www/late/a.html"
wwait late/a.html late-1 || { echo "FAIL: file in a new directory was not served"; ok=0; }
wfetch late/a.html >/dev/null
echo "late-2" > "$DATA/www/late/a.html"
if wwait late/a.html late-2; then echo "WATCH new-dir=ok"; else echo "FAIL: cache did not follow a file in a new directory ($(wfetch late/a.html))"; ok=0; fi
echo "sec-nested-ok" > "$DATA/www/sub/nested.new"; mv "$DATA/www/sub/nested.new" "$DATA/www/sub/nested.html"
wwait sub/nested.html sec-nested-ok || { echo "FAIL: cache did not follow the restored file"; ok=0; }

# 証明書のリロード（SIGHUP）
before=$(fp); mkcert 2; kill -HUP "$PID"; sleep 4; after=$(fp)
echo "CERT before=[$before] after=[$after]"
case "$after" in *localhost-2*) ;; *) echo "FAIL: certificate was not reloaded"; ok=0 ;; esac
code2=$(curl -sk -o /dev/null -w '%{http_code}' "https://localhost:$PORT/" || echo 000)
[ "$code2" = "200" ] || { echo "FAIL: serving after reload ($code2)"; ok=0; }

# F-178: capability mode 下の設定リロード（FreeBSD）
# 反映の目印は /n2/*（www/sub を指す追加ルート）。拒否される設定はこのルートを含まないので、
# 誤って受け入れると /n2/ が 404 になる。
if [ "$OS" = "freebsd" ]; then
  n2() { curl -sk -o r_n2.txt -w '%{http_code}' "https://localhost:$PORT/n2/nested.html" || echo 000; }
  ROUTE_SUB='[[route]]
[route.conditions]
host = "localhost"
path = "/n2/*"
[route.action]
type = "File"
path = "'"$DATA"'/www/sub"'
  # 1. 受け入れ: 登録済みルート配下のディレクトリを指すルートの追加
  write_cfg "$ROUTE_SUB"; kill -HUP "$PID"; sleep 3
  c1=$(n2)
  echo "RELOAD n2 http=$c1 body=[$(cat r_n2.txt 2>/dev/null)]"
  [ "$c1" = "200" ] && grep -q sec-nested-ok r_n2.txt || { echo "FAIL: config was not reloaded under capability mode"; ok=0; }
  # 2. 拒否: cap_enter 前に登録していない静的ルート
  write_cfg '[[route]]
[route.conditions]
host = "localhost"
path = "/other/*"
[route.action]
type = "File"
path = "'"$DATA"'/other"'
  kill -HUP "$PID"; sleep 3
  c2=$(n2)
  oc=$(curl -sk -o r_other.txt -w '%{http_code}' "https://localhost:$PORT/other/index.html" || echo 000)
  echo "REJECT-ROOT n2 http=$c2 other http=$oc"
  [ "$c2" = "200" ] || { echo "FAIL: unregistered static root was not rejected"; ok=0; }
  grep -q sec-other r_other.txt 2>/dev/null && { echo "FAIL: unregistered root was served"; ok=0; }
  grep -q 'was not registered before cap_enter' "$WORK/veil.log" || { echo "FAIL: no rejection log (root)"; ok=0; }
  # 3. 拒否: プロキシルート（connect(2) が要る）
  write_cfg '[[route]]
[route.conditions]
host = "localhost"
path = "/api/*"
[route.action]
type = "Proxy"
url = "http://127.0.0.1:9"'
  kill -HUP "$PID"; sleep 3
  c3=$(n2)
  echo "REJECT-PROXY n2 http=$c3"
  [ "$c3" = "200" ] || { echo "FAIL: proxy route was not rejected"; ok=0; }
  grep -q 'is not in the connect allowlist fixed at startup' "$WORK/veil.log" || { echo "FAIL: no rejection log (proxy)"; ok=0; }
  # 4. アクセスログの開き直し（logrotate の move + SIGHUP）
  write_cfg "$ROUTE_SUB"
  mv "$WORK/logs/access.log" "$WORK/logs/access.log.1"
  kill -HUP "$PID"; sleep 3
  curl -sk -o /dev/null "https://localhost:$PORT/after-rotate.html"; sleep 2
  echo "ACCESS-LOG new=[$(grep -c after-rotate "$WORK/logs/access.log" 2>/dev/null)] old=[$(grep -c after-rotate "$WORK/logs/access.log.1" 2>/dev/null)]"
  grep -q after-rotate "$WORK/logs/access.log" 2>/dev/null || { echo "FAIL: access log was not reopened"; ok=0; }
  c4=$(n2)
  [ "$c4" = "200" ] || { echo "FAIL: serving after rotation ($c4)"; ok=0; }
  # 5. リロードで足したルートの途中のリンク（B-621 の 4 回目）: `cur -> rel/7`（www の中の相対リンク）を通るルートを
  # 足す。ルートの実体のパスは www の実体のパスに fd でたどった名前（rel/7）をつないだもので、実体のパスで書いた中を
  # 指す絶対リンク（abs.html）も配る（以前は設定に書いた `www/cur` を前置きにしたので 404 だった）
  mkdir -p "$DATA/www/rel/7"; echo "sec-rel-7" > "$DATA/www/rel/7/index.html"
  WWWC=$(cd "$DATA/www" && pwd -P)
  ln -s "$WWWC/rel/7/index.html" "$DATA/www/rel/7/abs.html"
  ln -s rel/7 "$DATA/www/cur"
  write_cfg "$ROUTE_SUB"'
[[route]]
[route.conditions]
host = "localhost"
path = "/cur/*"
[route.action]
type = "File"
path = "'"$DATA"'/www/cur"'
  hup_check "$PID" "$WORK/veil.log" || { echo "FAIL: the reload adding a route through a link was not accepted"; ok=0; }
  for f in index.html abs.html; do
    c5=$(curl -sk -o r_cur.txt -w '%{http_code}' "https://localhost:$PORT/cur/$f" || echo 000)
    echo "RELOAD-LINKED-ROOT $f http=$c5 body=[$(cat r_cur.txt 2>/dev/null)]"
    [ "$c5" = "200" ] && grep -q sec-rel-7 r_cur.txt || { echo "FAIL: route added through a link did not serve $f"; ok=0; }
  done
  grep -E 'Failed to reload configuration' "$WORK/veil.log" | sed 's/^.*Failed/Failed/' | head -4
fi

if [ "$OS" = "netbsd" ]; then
  owner=$(ps -o user= -p "$PID" 2>/dev/null | tr -d ' ')
  echo "PROCESS user=[$owner]"
  [ "$owner" = "$USER_NAME" ] || { echo "FAIL: privileges were not dropped"; ok=0; }
fi

kill "$PID" 2>/dev/null; sleep 1

# B-621: 1 つのファイルのルート（上の single_file_case）
case "$OS" in openbsd|freebsd) single_file_case ;; esac
# B-621 の 5 回目: capability mode に入らない FreeBSD のリロード（上の cur_switch_case）
case "$OS" in freebsd) cur_switch_case ;; esac

# F-182: capability mode 下でも接続ブローカー経由で上流へプロキシできる。
if [ "$OS" = "freebsd" ]; then
  BK="$WORK/backend"; mkdir -p "$BK/www/up" "$BK/www/up2" "$BK/www/host" "$BK/www/grp" "$BK/www/uds"
  for d in up up2 host grp uds; do echo "backend-$d" > "$BK/www/$d/index.html"; done
  # ルートのパス接頭辞（/up 等）は外して上流へ転送されるので、上流のルートにも置く。
  echo "backend-root" > "$BK/www/index.html"
  bk_cfg() {
    cat > "$BK/$2.toml" <<B
[server]
listen = "$1"
threads = 1
[tls]
cert_path = "$DATA/cert.pem"
key_path = "$DATA/key.pem"
[logging]
level = "warn"
[[route]]
[route.conditions]
path = "/*"
[route.action]
type = "File"
path = "$BK/www"
index = "index.html"
B
  }
  BSOCK="$WORK/backend.sock"
  bk_cfg "127.0.0.1:18443" tcp
  bk_cfg "unix:$BSOCK" uds
  "$BIN" --config "$BK/tcp.toml" > "$BK/tcp.log" 2>&1 &
  BPID1=$!
  "$BIN" --config "$BK/uds.toml" > "$BK/uds.log" 2>&1 &
  BPID2=$!
  for i in $(seq 1 30); do
    curl -sk -o /dev/null "https://127.0.0.1:18443/up/index.html" \
      && curl -sk -o /dev/null --unix-socket "$BSOCK" "https://localhost/uds/index.html" && break
    sleep 1
  done
  # 上流は TLS（自己署名なので tls_insecure）。IP・ホスト名・UDS の 3 種類と、ヘルスチェック付きのグループ。
  UPSTREAMS='[upstreams.ip]
servers = ["https://127.0.0.1:18443"]
tls_insecure = true
[upstreams.host]
servers = ["https://localhost:18443"]
tls_insecure = true
[upstreams.uds]
servers = ["https://unix:'"$BSOCK"'"]
tls_insecure = true
[upstreams.pool]
servers = ["https://127.0.0.1:18443"]
tls_insecure = true
[upstreams.pool.health_check]
check_type = "http"
interval_secs = 1
path = "/grp/index.html"
timeout_secs = 2
healthy_statuses = [200]
use_tls = true
verify_cert = false
[[route]]
[route.conditions]
host = "localhost"
path = "/up/*"
[route.action]
type = "Proxy"
upstream = "ip"
[[route]]
[route.conditions]
host = "localhost"
path = "/host/*"
[route.action]
type = "Proxy"
upstream = "host"
[[route]]
[route.conditions]
host = "localhost"
path = "/uds/*"
[route.action]
type = "Proxy"
upstream = "uds"
[[route]]
[route.conditions]
host = "localhost"
path = "/grp/*"
[route.action]
type = "Proxy"
upstream = "pool"'
  write_cfg "$UPSTREAMS"
  "$BIN" --config "$WORK/veil.toml" > "$WORK/veil-br.log" 2>&1 &
  BRPID=$!
  for i in $(seq 1 60); do
    curl -sk -o /dev/null "https://localhost:$PORT/" && break; sleep 1
  done
  grep -q 'capability mode active' "$WORK/veil-br.log" || { echo "FAIL: capability mode was not entered with upstreams"; ok=0; }
  # ヘルスチェックがブローカー経由で通り、upstream が healthy のままであることを見るため少し待つ
  sleep 4
  for d in up host uds grp; do
    c=$(curl -sk -o "r_$d.txt" -w '%{http_code}' "https://localhost:$PORT/$d/index.html" || echo 000)
    echo "BROKER $d http=$c body=[$(cat "r_$d.txt" 2>/dev/null)]"
    [ "$c" = "200" ] && grep -q "backend-" "r_$d.txt" || { echo "FAIL: proxy via connect broker ($d)"; ok=0; }
  done
  # ブローカーは本体と同じ利用者で別プロセスとして動く
  bpid=$(pgrep -P "$BRPID" 2>/dev/null | head -1)
  echo "BROKER pid=[$bpid] user=[$(ps -o user= -p "$bpid" 2>/dev/null | tr -d ' ')] main_user=[$(ps -o user= -p "$BRPID" | tr -d ' ')]"
  [ -n "$bpid" ] || { echo "FAIL: connect broker process not found"; ok=0; }
  # リロード: 同じ上流のままの変更は通り、許可リスト外の上流を足すと拒否される
  write_cfg "$UPSTREAMS
[[route]]
[route.conditions]
host = \"localhost\"
path = \"/up2/*\"
[route.action]
type = \"Proxy\"
upstream = \"ip\""
  kill -HUP "$BRPID"; sleep 3
  c=$(curl -sk -o r_up2.txt -w '%{http_code}' "https://localhost:$PORT/up2/index.html" || echo 000)
  echo "BROKER reload-same-target http=$c body=[$(cat r_up2.txt 2>/dev/null)]"
  [ "$c" = "200" ] && grep -q backend- r_up2.txt || { echo "FAIL: reload with an allowed upstream"; ok=0; }
  write_cfg "$UPSTREAMS
[[route]]
[route.conditions]
host = \"localhost\"
path = \"/new/*\"
[route.action]
type = \"Proxy\"
url = \"http://127.0.0.1:18081\""
  kill -HUP "$BRPID"; sleep 3
  grep -q 'is not in the connect allowlist fixed at startup' "$WORK/veil-br.log" || { echo "FAIL: new upstream target was not rejected"; ok=0; }
  c=$(curl -sk -o /dev/null -w '%{http_code}' "https://localhost:$PORT/up/index.html" || echo 000)
  [ "$c" = "200" ] || { echo "FAIL: serving after rejected reload ($c)"; ok=0; }
  # ブローカーが死んだら本体も終了コード 1 で終わる（fail-closed）
  if [ -n "$bpid" ]; then
    kill -9 "$bpid"
    for i in $(seq 1 10); do kill -0 "$BRPID" 2>/dev/null || break; sleep 1; done
    if kill -0 "$BRPID" 2>/dev/null; then
      echo "FAIL: main process survived the broker"; kill "$BRPID"; ok=0
    else
      wait "$BRPID"; brc=$?
      echo "BROKER-DEATH exit=$brc"
      [ "$brc" = "1" ] || { echo "FAIL: unexpected exit status after broker death ($brc)"; ok=0; }
    fi
  else
    kill "$BRPID" 2>/dev/null
  fi
  grep -q 'panicked at' "$WORK/veil-br.log" && { echo "FAIL: panic (broker)"; grep -A5 'panicked at' "$WORK/veil-br.log"; ok=0; }
  kill "$BPID1" "$BPID2" 2>/dev/null; sleep 1
fi
# F-181: capability mode を要求したのに入れない構成（HTTP/3。cap_enter の後に UDP のソケットを作る）は起動を中止する。
# allow_security_failures = true なら警告して rights 制限のみで起動する。
# B-163 で平文のリスナー（listen_cleartext）は阻害要因ではなくなった（そのワーカーの bind もバリアで待つ）ので、
# こちらは capability mode に入って平文でも配信できることを確かめる。
if [ "$OS" = "freebsd" ]; then
  H3CFG='[http3]
enabled = true'
  SERVER_EXTRA='listen_cleartext = "127.0.0.1:9080"
enable_secure_redirect = false'
  write_cfg ""
  "$BIN" --config "$WORK/veil.toml" > "$WORK/veil-ct.log" 2>&1 &
  CPID=$!
  cc=000
  for i in $(seq 1 30); do
    cc=$(curl -s -o /dev/null -w '%{http_code}' -H 'host: localhost' "http://127.0.0.1:9080/" || echo 000)
    [ "$cc" = "200" ] && break; sleep 1
  done
  echo "CLEARTEXT-CAPMODE http=$cc"
  [ "$cc" = "200" ] || { echo "FAIL: listen_cleartext + capability mode did not serve"; tail -5 "$WORK/veil-ct.log"; ok=0; }
  grep -q 'entered capability mode' "$WORK/veil-ct.log" || { echo "FAIL: listen_cleartext did not enter capability mode"; ok=0; }
  kill "$CPID" 2>/dev/null; sleep 1
  SERVER_EXTRA=""
  write_cfg "$H3CFG"
  "$BIN" --config "$WORK/veil.toml" > "$WORK/veil-fc.log" 2>&1 &
  FPID=$!
  for i in $(seq 1 20); do kill -0 "$FPID" 2>/dev/null || break; sleep 1; done
  if kill -0 "$FPID" 2>/dev/null; then
    echo "FAIL: capability mode + HTTP/3 did not abort"; kill "$FPID"; ok=0
  else
    wait "$FPID"; frc=$?
    echo "FAIL-CLOSED exit=$frc"
    [ "$frc" = "1" ] || { echo "FAIL: unexpected exit status ($frc)"; ok=0; }
    grep -q 'aborting startup' "$WORK/veil-fc.log" || { echo "FAIL: no abort reason"; tail -5 "$WORK/veil-fc.log"; ok=0; }
  fi
  SEC_SAVED="$SEC"
  SEC="$SEC
allow_security_failures = true"
  write_cfg "$H3CFG"
  "$BIN" --config "$WORK/veil.toml" > "$WORK/veil-fo.log" 2>&1 &
  OPID=$!
  oc=000
  for i in $(seq 1 30); do
    oc=$(curl -sk -o /dev/null -w '%{http_code}' "https://localhost:$PORT/" || echo 000)
    [ "$oc" = "200" ] && break; sleep 1
  done
  echo "ALLOW-FAILURES http=$oc"
  [ "$oc" = "200" ] || { echo "FAIL: allow_security_failures = true did not start"; tail -5 "$WORK/veil-fo.log"; ok=0; }
  grep -q 'continuing in rights-limited mode' "$WORK/veil-fo.log" || { echo "FAIL: no rights-limited warning"; ok=0; }
  kill "$OPID" 2>/dev/null; sleep 1
  grep -q 'panicked at' "$WORK/veil-ct.log" "$WORK/veil-fc.log" "$WORK/veil-fo.log" && { echo "FAIL: panic (fail-closed)"; ok=0; }
  SEC="$SEC_SAVED"; SERVER_EXTRA=""
fi
# B-344: capability mode でも [logging] のファイルへ書ける（日付の付いた名前。次の日のファイルを作れるよう、
# ログのディレクトリの fd を cap_enter 前に登録する。0 時の切り替えそのものは単体試験が fork した子で確かめる）
if [ "$OS" = "freebsd" ]; then
  mkdir -p "$WORK/applog"
  LOGGING_EXTRA="app_file_path = \"$WORK/applog/veil.log\"
error_file_path = \"$WORK/applog/veil.error.log\""
  write_cfg ""
  "$BIN" --config "$WORK/veil.toml" > "$WORK/veil-lf.log" 2>&1 &
  LPID=$!
  lc=000
  for i in $(seq 1 30); do
    lc=$(curl -sk -o /dev/null -w '%{http_code}' "https://localhost:$PORT/" || echo 000)
    [ "$lc" = "200" ] && break; sleep 1
  done
  # ログのスレッドは flush_interval_ms（1 秒）ごとに書き出す
  sleep 3
  day=$(date +%Y%m%d)
  echo "LOG-FILE http=$lc files=[$(ls "$WORK/applog" | tr '\n' ' ')]"
  [ "$lc" = "200" ] || { echo "FAIL: capability mode with [logging] files did not serve"; tail -5 "$WORK/veil-lf.log"; ok=0; }
  grep -q 'capability mode active' "$WORK/applog/veil-$day.log" 2>/dev/null \
    || { echo "FAIL: the app log file was not written in capability mode"; tail -5 "$WORK/applog/veil-$day.log" 2>/dev/null; ok=0; }
  grep -q 'registered the directory fd of log file' "$WORK/applog/veil-$day.log" 2>/dev/null \
    || { echo "FAIL: the log directory was not registered before cap_enter"; ok=0; }
  [ -e "$WORK/applog/veil.log" ] && { echo "FAIL: an undated log file was created"; ok=0; }
  kill "$LPID" 2>/dev/null; sleep 1
  grep -q 'panicked at' "$WORK/veil-lf.log" "$WORK/applog/"* 2>/dev/null && { echo "FAIL: panic (log files)"; ok=0; }
  LOGGING_EXTRA=""
fi
# B-507: root で起動して降格する構成でも 1024 未満のポートを開ける（リスナーは降格の前に bind する。以前は降格の後に
# bind していて EACCES になり、終了コード 0 で終わっていた）。OS のサンドボックスはそのまま掛ける
case "$OS" in
  netbsd) LOW_USER="$USER_NAME"; LOW_SEC="$SEC" ;;
  *) LOW_USER=www; LOW_SEC="$SEC
drop_privileges_user = \"www\"" ;;
esac
SEC_SAVED="$SEC"; PORT_SAVED="$PORT"
SEC="$LOW_SEC"; PORT=443; SERVER_EXTRA=""; LOGGING_EXTRA=""
write_cfg ""
"$BIN" --config "$WORK/veil.toml" > "$WORK/veil-low.log" 2>&1 &
LOWPID=$!
lowc=000
for i in $(seq 1 30); do
  lowc=$(curl -sk -o /dev/null -w '%{http_code}' "https://localhost:443/" || echo 000)
  [ "$lowc" = "200" ] && break; sleep 1
done
lowuser=$(ps -o user= -p "$LOWPID" 2>/dev/null | tr -d ' ')
echo "LOW-PORT http=$lowc user=[$lowuser]"
[ "$lowc" = "200" ] || { echo "FAIL: port 443 with a privilege drop did not serve"; tail -8 "$WORK/veil-low.log"; ok=0; }
[ "$lowuser" = "$LOW_USER" ] || { echo "FAIL: not running as $LOW_USER after the privilege drop ($lowuser)"; ok=0; }
# B-621 の 5・6 回目: 降格した利用者（www）の capability mode の中で、読めず検索だけ許すディレクトリ（0711）の下のルートを
# 足すリロード（root には権限が効かないので、この段でだけ確かめられる）。足したルートのディレクトリは 1 回の openat で開く
# （4 回目は 1 段ずつたどって開き、途中の段を読み取りで開けなかった）。実体のパスはたどれず分からないので、そのルートは
# 絶対リンクをたどらない（6 回目: 5 回目は字句のパスを前置きにし、次の起動が断る絶対リンクを受け付けることがあった）:
# 1 つのファイルのルートとディレクトリのルートは配り、その中の相対リンクは配り、絶対リンクは 404。名前が絶対リンクの 1 つの
# ファイルのルートを足すリロードは断られる（中にとどまる相対リンクだけをたどることと、再起動を示す）。7 回目: 起動時の
# ディレクトリより上へ出る相対リンクも、リンクを読む前に読めないディレクトリで断られるので、外へ出る断りでなく同じ断りに
# なる。再起動の後は（起動はパスで開くので実体のパスが分かり）絶対リンクも配る
P7RESTART=0
LOGF="$WORK/veil-low.log"
P7_MSG='cannot be read by this process'
p7_route() { # p7_route <要求のパス> <path>
  printf '[[route]]\n[route.conditions]\nhost = "localhost"\npath = "%s"\n[route.action]\ntype = "File"\npath = "%s"\n' "$1" "$2"
}
p7_expect() { # p7_expect <段> <要求のパス> <コード> [本文]
  c7=$(curl -sk -o r_711.txt -w '%{http_code}' "https://localhost:443$2" 2>/dev/null); [ -n "$c7" ] || c7=000
  b7=$(cat r_711.txt 2>/dev/null)
  echo "LOW-PORT search-only-dir $1 $2 http=$c7 body=[$b7]"
  if [ "$c7" = "$3" ] && { [ -z "${4:-}" ] || [ "$b7" = "$4" ]; }; then return 0; fi
  echo "FAIL: search-only directory ($1): $2 returned $c7 [$b7], want $3${4:+ [$4]}"; tail -5 "$LOGF"; ok=0; return 1
}
if [ "$OS" = "freebsd" ] && [ "$lowc" = "200" ]; then
  P7="$DATA/www/p711"; rm -rf "$P7"; mkdir -p "$P7/site"; echo "sec-711" > "$P7/site/f711.txt"
  P7C=$(cd "$P7/site" && pwd -P)
  ln -s f711.txt "$P7/site/rel711.txt"
  ln -s "$P7C/f711.txt" "$P7/site/abs711.txt"
  chmod 711 "$P7"; chmod 755 "$P7/site"; chmod 644 "$P7/site/f711.txt"
  P7ROUTES="$(p7_route /f711.txt "$P7/site/f711.txt")
$(p7_route '/p711/*' "$P7/site")"
  write_cfg "$P7ROUTES"
  if hup_check "$LOWPID" "$WORK/veil-low.log"; then
    # 5 回目からの行（そのまま。回の間で比べる）
    c7=$(curl -sk -o r_711.txt -w '%{http_code}' "https://localhost:443/f711.txt" || echo 000)
    echo "LOW-PORT search-only-dir http=$c7 body=[$(cat r_711.txt 2>/dev/null)]"
    [ "$c7" = "200" ] && grep -q sec-711 r_711.txt || { echo "FAIL: a route added below a search-only directory was not served by the unprivileged process"; tail -5 "$WORK/veil-low.log"; ok=0; }
    # 6 回目: ディレクトリのルートの相対リンクは配り、絶対リンクは 404
    p7_expect reload /p711/rel711.txt 200 sec-711
    p7_expect reload /p711/abs711.txt 404
  else
    echo "FAIL: the reload adding a route below a search-only directory was not accepted (unprivileged, capability mode)"; grep 'Failed to reload configuration' "$WORK/veil-low.log" | tail -2; ok=0
  fi
  # 7 回目: 起動時のディレクトリ（$DATA/www）より上へ出る相対リンクの 1 つのファイルのルートを足すリロードも、同じ断り
  # （外へ出る断りではない。起動でも断られる設定なので、再起動の段の設定には残さない）
  echo "sec-711-outside" > "$DATA/outside711.txt"
  ln -s ../../../outside711.txt "$P7/site/relout711.txt"
  write_cfg "$P7ROUTES
$(p7_route /relout711.txt "$P7/site/relout711.txt")"
  p7_lv=$(grep -c "$P7_MSG" "$WORK/veil-low.log"); p7_lo=$(grep -c 'leads outside' "$WORK/veil-low.log")
  if hup_refused "$LOWPID" "$WORK/veil-low.log" && [ "$(grep -c "$P7_MSG" "$WORK/veil-low.log")" -gt "$p7_lv" ] \
    && [ "$(grep -c 'leads outside' "$WORK/veil-low.log")" = "$p7_lo" ]; then
    echo "LOW-PORT search-only-dir relative-out-reload=refused"
    p7_expect refused-rel /f711.txt 200 sec-711
  else
    echo "FAIL: the reload adding a single-file route whose file is a relative link climbing above the startup directory below a search-only directory was not refused with the expected message"; grep 'Failed to reload configuration' "$WORK/veil-low.log" | tail -2; ok=0
  fi
  rm -f "$DATA/outside711.txt" "$P7/site/relout711.txt"
  # 名前が絶対リンクの 1 つのファイルのルートを足すリロードは断られ、動いている設定のまま
  write_cfg "$P7ROUTES
$(p7_route /abs711.txt "$P7/site/abs711.txt")"
  p7_lv=$(grep -c "$P7_MSG" "$WORK/veil-low.log")
  if hup_refused "$LOWPID" "$WORK/veil-low.log" && [ "$(grep -c "$P7_MSG" "$WORK/veil-low.log")" -gt "$p7_lv" ]; then
    echo "LOW-PORT search-only-dir absolute-link-reload=refused"
    p7_expect refused /f711.txt 200 sec-711
    p7_expect refused /p711/abs711.txt 404
  else
    echo "FAIL: the reload adding a single-file route whose file is an absolute link below a search-only directory was not refused with the expected message"; grep 'Failed to reload configuration' "$WORK/veil-low.log" | tail -2; ok=0
  fi
  P7RESTART=1
fi
kill "$LOWPID" 2>/dev/null; sleep 1
grep -q 'panicked at' "$WORK/veil-low.log" && { echo "FAIL: panic (low port)"; ok=0; }
# 再起動（断られた設定のまま起動する）: 実体のパスが分かるので、実体のパスで書いた絶対リンクも配る
if [ "$P7RESTART" = "1" ]; then
  LOGF="$WORK/veil-low2.log"
  "$BIN" --config "$WORK/veil.toml" > "$LOGF" 2>&1 &
  LOW2PID=$!
  low2=000
  for i in $(seq 1 30); do
    low2=$(curl -sk -o /dev/null -w '%{http_code}' "https://localhost:443/" || echo 000)
    [ "$low2" = "200" ] && break; sleep 1
  done
  if [ "$low2" = "200" ]; then
    p7_expect restart /abs711.txt 200 sec-711
    p7_expect restart /p711/abs711.txt 200 sec-711
    p7_expect restart /p711/rel711.txt 200 sec-711
  else
    echo "FAIL: the restart with the routes below a search-only directory did not serve"; tail -8 "$LOGF"; ok=0
  fi
  kill "$LOW2PID" 2>/dev/null; sleep 1
  grep -q 'panicked at' "$LOGF" && { echo "FAIL: panic (low port, restart)"; ok=0; }
  rm -rf "$P7"
fi
SEC="$SEC_SAVED"; PORT="$PORT_SAVED"
if grep -q 'panicked at' "$WORK/veil.log"; then echo "FAIL: panic"; grep -A5 'panicked at' "$WORK/veil.log"; ok=0; fi
grep -iE 'capability mode|pledge|unveil|chroot|privilege' "$WORK/veil.log" | head -12
if [ "$ok" = "1" ]; then echo "SECURITY_E2E=PASS"; exit 0; fi
echo "SECURITY_E2E=FAIL"; tail -20 "$WORK/veil.log"; exit 1
