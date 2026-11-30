#!/usr/bin/env bash
# F-251: deb / rpm を systemd の動くコンテナで入れて、既定の設定で動くか・上げる・消すを確かめる。
#
#   packaging/scripts/test-package.sh <deb|rpm> <base-image> <package-file>
#   packaging/scripts/test-package.sh <deb|rpm> <base-image> --repo <setup-script> <repo-url>
#
#   --repo: パッケージのファイルではなく、署名付きのリポジトリから入れる（setup-script は packaging/repos/ の
#   apt-setup.sh・dnf-setup.sh。文書と同じ手順で、VEIL_REPO_URL を <repo-url> に置き換える。F-251）。
#
# 確かめること:
#   1. 新しく入れる: deb は入れただけで有効・起動、rpm は enable --now の後に起動。/・/quickstart.html・h2c が 200、
#      アクセスログが journald に出る、既定の設定が /etc/veil/config.toml（root:veil 0640）
#   2. 設定を書き換えて入れ直す（上げるのと同じ扱い）: 書き換えが残り、サービスが動いている
#   2b. 1024 未満のポート: 同梱の設定（root で起動して veil へ降格する）のまま 80 番を開ける
#   3. 消す: サービスが止まる。deb の purge で設定が消える
#   4. 前の版の /var/etc/veil/config.toml がある状態で入れる: それを使い続ける（VEIL_CONFIG）
set -euo pipefail

KIND="${1:?deb|rpm}"; BASE="${2:?base image}"; SRC="${3:?package file or --repo}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TAG="veil-pkgtest:$(echo "$BASE" | tr ':/' '--')"
NAME="veil-pkgtest-$$"
FAILS=0
ok() { echo "ok   $*"; }
bad() { echo "FAIL $*"; echo "::error title=package test ($KIND $BASE)::$*"; FAILS=$((FAILS+1)); }

docker build -q -t "$TAG" --build-arg BASE="$BASE" -f "$SCRIPT_DIR/docker/Dockerfile.test-systemd" "$SCRIPT_DIR/docker" >/dev/null

start_box() {
    docker rm -f "$NAME" >/dev/null 2>&1 || true
    docker run -d --privileged --cgroupns=host -v /sys/fs/cgroup:/sys/fs/cgroup:rw --name "$NAME" "$TAG" >/dev/null
    for _ in $(seq 1 60); do
        docker exec "$NAME" systemctl is-system-running --wait 2>/dev/null | grep -qE 'running|degraded' && return 0
        sleep 1
    done
}
trap 'docker rm -f "$NAME" >/dev/null 2>&1 || true' EXIT
x() { docker exec "$NAME" bash -c "$1"; }

install_pkg() {
    if [ "$SRC" = --repo ]; then
        x "$REPO_SETUP"
        if [ "$KIND" = deb ]; then x 'DEBIAN_FRONTEND=noninteractive apt-get install -y -qq veil' ; else x 'dnf install -y -q veil'; fi
    else
        docker cp "$SRC" "$NAME:/root/veil.$KIND"
        if [ "$KIND" = deb ]; then x 'DEBIAN_FRONTEND=noninteractive apt-get install -y -qq -o Dpkg::Options::=--force-confold /root/veil.deb'
        else x 'dnf install -y -q /root/veil.rpm'; fi
    fi
}
if [ "$SRC" = --repo ]; then
    REPO_SETUP="$(sed "s|VEIL_REPO_URL|${5:?repo url}|g" "${4:?setup script}")"
fi

wait_active() {
    for _ in $(seq 1 30); do x 'systemctl is-active -q veil' && return 0; sleep 1; done
    return 1
}
check_serving() {
    local label="$1"
    if wait_active; then ok "$label: service active"; else bad "$label: service not active"; x 'journalctl -u veil --no-pager -n 40' || true; return; fi
    local code
    for p in / /quickstart.html; do
        code="$(x "curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:8080$p" || true)"
        [ "$code" = 200 ] && ok "$label: GET $p" || bad "$label: GET $p -> $code"
    done
    code="$(x "curl -s --http2-prior-knowledge -o /dev/null -w '%{http_code} %{http_version}' http://127.0.0.1:8080/" || true)"
    [ "$code" = "200 2" ] && ok "$label: h2c" || bad "$label: h2c -> $code"
    # ログは非同期に書き出されるので少し待つ
    local seen=0
    for _ in $(seq 1 10); do
        if x 'journalctl -u veil --no-pager | grep -q "type=access.*path=/quickstart.html"'; then seen=1; break; fi
        sleep 1
    done
    [ "$seen" = 1 ] && ok "$label: access log in journald" || bad "$label: no access log"
}

# 1. 新しく入れる
start_box
install_pkg
if [ "$KIND" = deb ]; then
    x 'systemctl is-enabled -q veil' && ok "deb: enabled on install" || bad "deb: not enabled on install"
else
    x 'systemctl is-active -q veil' && bad "rpm: started on install (should not)" || ok "rpm: not started on install"
    x 'systemctl enable --now veil'
fi
check_serving "fresh install"
perm="$(x 'stat -c "%U:%G %a" /etc/veil/config.toml')"
[ "$perm" = "root:veil 640" ] && ok "config owner/mode $perm" || bad "config owner/mode $perm (want root:veil 640)"
x 'journalctl -u veil --no-pager | grep -q "Config File: /etc/veil/config.toml (from default path)"' && ok "reads the default path" || bad "did not read /etc/veil/config.toml from the default path"
x 'ps -o user= -C veil | sort -u | grep -qx veil' && ok "runs as the veil user after dropping privileges" || bad "not running as veil"
# F-290: ソフトウェアセンターが出すアイコンと AppStream のメタデータ
x 'test -s /usr/share/icons/hicolor/256x256/apps/veil.png && test -s /usr/share/metainfo/io.github.aofusa.veil.metainfo.xml' \
    && ok "icons and AppStream metadata installed" || bad "missing /usr/share/icons/hicolor/256x256/apps/veil.png or the AppStream metadata"

# 2. 書き換えて入れ直す
x 'sed -i "s/^level = \"info\"/level = \"info\"  # edited/" /etc/veil/config.toml'
install_pkg
if [ "$KIND" = deb ]; then x 'DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --reinstall -o Dpkg::Options::=--force-confold '"$([ "$SRC" = --repo ] && echo veil || echo /root/veil.deb)"
else x "dnf reinstall -y -q $([ "$SRC" = --repo ] && echo veil || echo /root/veil.rpm)"; fi
x 'grep -q "# edited" /etc/veil/config.toml' && ok "reinstall keeps the edited configuration" || bad "reinstall overwrote the configuration"
check_serving "after reinstall"

# 2b. 1024 未満のポート: 同梱の設定（root で起動して veil へ降格する）のまま 80 番を開けること。
#     Docker は私的な netns の net.ipv4.ip_unprivileged_port_start を 0 にするので、ホストと同じ 1024 に戻してから確かめる
#     （戻さないと、降格の後に bind していた頃でも通ってしまう）
x 'echo 1024 > /proc/sys/net/ipv4/ip_unprivileged_port_start'
x 'sed -i "s|^listen_cleartext = .*|listen_cleartext = \"127.0.0.1:80\"|" /etc/veil/config.toml && systemctl restart veil'
if wait_active; then
    code="$(x "curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:80/" || true)"
    [ "$code" = 200 ] && ok "privileged port: GET / on port 80" || { bad "privileged port: GET / on port 80 -> $code"; x 'journalctl -u veil --no-pager -n 20' || true; }
    x 'ps -o user= -C veil | sort -u | grep -qx veil' && ok "privileged port: runs as the veil user" || bad "privileged port: not running as veil"
else
    bad "privileged port: service not active with listen_cleartext on port 80"; x 'journalctl -u veil --no-pager -n 40' || true
fi
x 'sed -i "s|^listen_cleartext = .*|listen_cleartext = \"127.0.0.1:8080\"|" /etc/veil/config.toml && systemctl restart veil'
wait_active || bad "privileged port: service did not come back on port 8080"

# 3. 消す
if [ "$KIND" = deb ]; then
    x 'DEBIAN_FRONTEND=noninteractive apt-get remove -y -qq veil'
    x 'systemctl is-active -q veil' && bad "remove: still running" || ok "remove: stopped"
    x 'test -f /etc/veil/config.toml' && ok "remove keeps the configuration" || bad "remove deleted the configuration"
    x 'DEBIAN_FRONTEND=noninteractive apt-get purge -y -qq veil'
    x 'test ! -e /etc/veil/config.toml' && ok "purge deletes the configuration" || bad "purge left /etc/veil/config.toml"
else
    x 'dnf remove -y -q veil'
    x 'systemctl is-active -q veil' && bad "remove: still running" || ok "remove: stopped"
fi

# 4. 前の版（/var/etc/veil）の利用者
start_box
x 'mkdir -p /var/etc/veil /srv/old && echo "<h1>old config</h1>" > /srv/old/index.html && printf "[server]\nlisten_cleartext = \"127.0.0.1:8080\"\nenable_secure_redirect = false\n[[route]]\n[route.conditions]\npath = \"/\"\n[route.action]\ntype = \"File\"\npath = \"/srv/old/\"\n" > /var/etc/veil/config.toml'
install_pkg
[ "$KIND" = rpm ] && x 'systemctl enable --now veil'
wait_active || true
body="$(x 'curl -s http://127.0.0.1:8080/' || true)"
grep -q 'old config' <<<"$body" && ok "migration: keeps using /var/etc/veil/config.toml" || bad "migration: did not use /var/etc/veil/config.toml"

if [ "$FAILS" -gt 0 ]; then echo "PACKAGE TEST ($KIND $BASE): $FAILS failure(s)"; exit 1; fi
echo "PACKAGE TEST ($KIND $BASE): ALL OK"
