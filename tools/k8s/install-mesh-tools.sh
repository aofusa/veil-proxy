#!/usr/bin/env bash
# F-376: メッシュの E2E（tools/k8s/mesh-e2e.sh・linkerd-e2e.sh）に使う istioctl・linkerd の CLI を、版とハッシュを固定して
# 入れる（linux/amd64 の runner）。kind は tools/release/install-k8s-tools.sh が入れる。
#
#   tools/k8s/install-mesh-tools.sh <bin-dir> [istio|linkerd|all]
#
# 版は台本の既定（mesh-e2e.sh の ISTIO_VERSION・linkerd-e2e.sh の VEIL_LINKERD_VERSION）と docker/Dockerfile.mesh-* の
# 土台のイメージに合わせる。版を上げるときは 4 か所を同じ変更で直す。
set -euo pipefail
BIN="${1:?bin dir}"; WHAT="${2:-all}"; mkdir -p "$BIN"
W="$(mktemp -d)"; cd "$W"
fetch() { curl -fsSL --retry 3 -o "$2" "$1"; echo "$3  $2" | sha256sum -c - >/dev/null || { echo "checksum mismatch: $1" >&2; exit 1; }; }
case "$WHAT" in istio|all)
  fetch https://github.com/istio/istio/releases/download/1.31.1/istioctl-1.31.1-linux-amd64.tar.gz istioctl.tgz a44563904f22f2a8bf6ac4fff1b0bad9f718587c2be6aa807b83fe9049910639
  tar xzf istioctl.tgz istioctl && install -m 0755 istioctl "$BIN/istioctl"
  "$BIN/istioctl" version --remote=false ;;
esac
case "$WHAT" in linkerd|all)
  fetch https://github.com/linkerd/linkerd2/releases/download/edge-26.10.1/linkerd2-cli-edge-26.10.1-linux-amd64 linkerd 66d634f5318c8016f0b5face246a688964b6e2c86d6c3be34be68ab9fcd2a8cc
  install -m 0755 linkerd "$BIN/linkerd"
  "$BIN/linkerd" version --client ;;
esac
cd /; rm -rf "$W"
