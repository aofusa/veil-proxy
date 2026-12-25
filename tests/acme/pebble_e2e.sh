#!/usr/bin/env bash
# ACME（F-05）の E2E: Pebble（Let's Encrypt のテスト用 ACME サーバ）から HTTP-01 で証明書を発行し、
# veil が仮の自己署名証明書から発行済み証明書へ無停止で切り替わることを確かめる。
#
#   cargo build --features full && tests/acme/pebble_e2e.sh [path/to/veil]
#
# 必要なもの: docker（ghcr.io/letsencrypt/pebble）、openssl、curl。Pebble はホストのネットワークで動かし、
# veil.localhost（= ループバック）の :5002 に HTTP-01 の検証を送る。
#
# VEIL_ACME_E2E_TMPDIR=<ディレクトリ>: 作業ディレクトリを作る場所（既定は target/tmp）。
#
# VEIL_ACME_E2E_LANDLOCK=0: Landlock を掛けずに回す（既定は掛ける。配信するディレクトリと共有ライブラリだけを読ませ、
# 名前解決のファイル・証明書・鍵・置き場所・Pebble の CA は許可に入れない。CA と話す発行のスレッドはファイルを何も開けず、
# ファイルの仕事は Landlock の外の手伝いのスレッドが行う。directory_url の localhost は、名前解決のファイルを読む専用の
# ruleset の制御プレーンの名前解決のスレッドが引く。F-345）。
#
# VEIL_ACME_E2E_DROP_USER=<利用者>（root で回す）: root で起動して `drop_privileges_user` で降格する構成で確かめる。
# 証明書のディレクトリと `storage_dir` は先に作らず、veil に作らせる。veil が root で作った置き場所・仮の証明書・目印が
# 降格先の持ち物になり、降格後の発行のスレッドが発行まで進むこと（以前は root の 0700 のまま残って読めず、仮の
# 証明書のまま黙って動き続けた）。
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
VEIL="${1:-$ROOT/target/debug/veil}"
# snap 版 docker は /tmp をマウントできないので target/ 配下に作る（VEIL_ACME_E2E_TMPDIR で変えられる）
TMP_BASE="${VEIL_ACME_E2E_TMPDIR:-$ROOT/target/tmp}"
mkdir -p "$TMP_BASE"
WORK="$(mktemp -d -p "$TMP_BASE")"
PEBBLE="veil-pebble-$$"
DOMAIN="veil.localhost"
PORT="${VEIL_ACME_E2E_PORT:-18443}"
VEIL_PID=""
cleanup() {
  [ -n "$VEIL_PID" ] && kill "$VEIL_PID" 2>/dev/null || true
  docker rm -f "$PEBBLE" >/dev/null 2>&1 || true
  rm -rf "$WORK"
}
trap cleanup EXIT

# B-1098: 外からの取得は一時的に失敗するので、やり直す
CA_URL=https://raw.githubusercontent.com/letsencrypt/pebble/main/test/certs/pebble.minica.pem
if ! curl -sfo "$WORK/pebble.minica.pem" --retry 5 --retry-delay 3 "$CA_URL"; then
  echo "failed to download the Pebble test CA certificate: $CA_URL" >&2
  exit 1
fi
cat > "$WORK/pebble.json" <<'JSON'
{"pebble": {"listenAddress": "0.0.0.0:14000", "managementListenAddress": "0.0.0.0:15000",
  "certificate": "test/certs/localhost/cert.pem", "privateKey": "test/certs/localhost/key.pem",
  "httpPort": 5002, "tlsPort": 5001, "ocspResponderURL": "", "externalAccountBindingRequired": false}}
JSON
# B-620: Pebble は検証の先の名前（$DOMAIN）を自分で引く。`*.localhost` をループバックへ解決するのは systemd-resolved の
# スタブだけなので、コンテナの resolv.conf が上流の DNS を直接指す環境では「no such host」で検証が失敗する。
# コンテナの /etc/hosts に書いて、環境の DNS に頼らない
docker run -d --name "$PEBBLE" --network host --add-host "$DOMAIN:127.0.0.1" -e PEBBLE_VA_NOSLEEP=1 \
  -v "$WORK/pebble.json:/test/config/pebble-config.json:ro" \
  ghcr.io/letsencrypt/pebble:latest -config /test/config/pebble-config.json >/dev/null
for _ in $(seq 1 50); do curl -s --cacert "$WORK/pebble.minica.pem" https://localhost:14000/dir >/dev/null && break; sleep 0.2; done

DROP_USER="${VEIL_ACME_E2E_DROP_USER:-}"
LANDLOCK="${VEIL_ACME_E2E_LANDLOCK:-1}"
SECURITY=""
if [ -n "$DROP_USER" ]; then
  [ "$(id -u)" = 0 ] || { echo "FAIL: VEIL_ACME_E2E_DROP_USER needs root"; exit 1; }
  id "$DROP_USER" >/dev/null 2>&1 || { echo "FAIL: no user $DROP_USER"; exit 1; }
  # 降格先の利用者が作業ディレクトリを辿れるようにする（mktemp は 0700）。証明書のディレクトリは veil に作らせる
  chmod 755 "$WORK"
  # 親のディレクトリを降格先が辿れない場所（0750 のホームの下など）では、veil が正しく動いても設定・CA の証明書・
  # 置き場所を読めず、発行に進めない。試験の置き場所の誤りとして先に止める
  runuser -u "$DROP_USER" -- test -x "$WORK" || {
    echo "FAIL: $DROP_USER cannot reach $WORK (set VEIL_ACME_E2E_TMPDIR to a directory every user can traverse, e.g. /tmp)"
    exit 1
  }
  mkdir -p "$WORK/www"
  SECURITY="drop_privileges_user = \"$DROP_USER\""
else
  mkdir -p "$WORK/www" "$WORK/tls"
fi
if [ "$LANDLOCK" = 1 ]; then
  SECURITY="$SECURITY
enable_landlock = true
landlock_read_paths = [\"$WORK/www\", \"/usr\", \"/lib\", \"/lib64\"]
landlock_write_paths = []"
fi
if [ -n "$SECURITY" ]; then
  SECURITY="[security]
$SECURITY"
fi
echo "acme ok" > "$WORK/www/index.html"
cat > "$WORK/config.toml" <<TOML
[server]
listen = "127.0.0.1:$PORT"
threads = 1
[logging]
level = "info"
$SECURITY
[tls]
cert_path = "$WORK/tls/cert.pem"
key_path = "$WORK/tls/key.pem"
reload_interval_secs = 1
[acme]
enabled = true
directory_url = "https://localhost:14000/dir"
directory_ca_cert = "$WORK/pebble.minica.pem"
contact = ["mailto:ops@example.com"]
domains = ["$DOMAIN"]
storage_dir = "$WORK/acme"
accept_terms_of_service = true
challenge_listen = "[::]:5002"
[[route]]
[route.conditions]
path = "/"
[route.action]
type = "File"
path = "$WORK/www"
TOML

"$VEIL" -c "$WORK/config.toml" > "$WORK/veil.log" 2>&1 &
VEIL_PID=$!
issuer() {
  echo | openssl s_client -connect "127.0.0.1:$PORT" -servername "$DOMAIN" 2>/dev/null \
    | openssl x509 -noout -issuer 2>/dev/null || true
}
for _ in $(seq 1 50); do curl -sk "https://127.0.0.1:$PORT/" >/dev/null && break; sleep 0.2; done
first="$(issuer)"
echo "initial certificate: $first"
case "$first" in *"$DOMAIN"*) echo "ok: temporary self-signed certificate served at startup";; *) echo "FAIL: no temporary certificate"; cat "$WORK/veil.log"; exit 1;; esac

ok=0
for _ in $(seq 1 60); do
  case "$(issuer)" in *Pebble*) ok=1; break;; esac
  sleep 1
done
[ "$ok" = 1 ] || { echo "FAIL: certificate not issued by Pebble"; cat "$WORK/veil.log"; exit 1; }
echo "ok: certificate issued via HTTP-01 and hot-reloaded ($(issuer))"
body=$(curl -s --resolve "$DOMAIN:$PORT:127.0.0.1" -k "https://$DOMAIN:$PORT/")
[ "$body" = "acme ok" ] || { echo "FAIL: body '$body'"; cat "$WORK/veil.log"; exit 1; }
echo "ok: HTTPS serves content with the issued certificate"
[ -f "$WORK/acme/account.key" ] && [ ! -f "$WORK/acme/placeholder" ] || { echo "FAIL: storage state"; ls -la "$WORK/acme"; cat "$WORK/veil.log"; exit 1; }
perm=$(stat -c %a "$WORK/tls/key.pem"); [ "$perm" = 600 ] || { echo "FAIL: key mode $perm"; cat "$WORK/veil.log"; exit 1; }
echo "ok: account key stored, placeholder removed, private key mode 600"
curl -s -o /dev/null -w "%{http_code} %{redirect_url}\n" "http://127.0.0.1:5002/some/path" -H "Host: $DOMAIN" | grep -q "301 https://$DOMAIN/some/path" \
  && echo "ok: challenge listener redirects other paths to https"
if [ "$LANDLOCK" = 1 ]; then
  grep -q "Landlock filesystem restrictions applied" "$WORK/veil.log" \
    && grep -q "Landlock: the ACME issuance thread can no longer open, create, remove or rename files" "$WORK/veil.log" \
    || { echo "FAIL: Landlock was not applied to the ACME issuance thread"; cat "$WORK/veil.log"; exit 1; }
  echo "ok: issued under Landlock (the issuance thread could not open files; a helper thread wrote them)"
fi
if [ -n "$DROP_USER" ]; then
  owner="$(ps -o user= -p "$VEIL_PID" | tr -d ' ')"
  [ "$owner" = "$DROP_USER" ] || { echo "FAIL: veil runs as '$owner', not $DROP_USER"; cat "$WORK/veil.log"; exit 1; }
  for f in "$WORK/acme" "$WORK/acme/account.key" "$WORK/tls" "$WORK/tls/key.pem" "$WORK/tls/cert.pem"; do
    o="$(stat -c %U "$f")"
    [ "$o" = "$DROP_USER" ] || { echo "FAIL: $f is owned by $o, not $DROP_USER"; ls -la "$WORK/acme" "$WORK/tls"; cat "$WORK/veil.log"; exit 1; }
  done
  if grep -q "issuance failed" "$WORK/veil.log"; then echo "FAIL: an issuance attempt failed"; cat "$WORK/veil.log"; exit 1; fi
  echo "ok: veil dropped to $DROP_USER, owns the storage and certificate directories it created, and issued the certificate"
fi
echo PASS
