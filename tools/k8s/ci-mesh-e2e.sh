#!/usr/bin/env bash
# F-376: メッシュのデータプレーンの E2E を 1 回の呼び出しで回す（CI の手動・週次のジョブと、手元の確認の両方で使う）。
# veil（musl・メッシュの feature）のイメージからサイドカーのイメージを作り、kind のクラスタで、サイドカーを全部 veil に
# した台本の全部と、veil と本家を混ぜた smoke を流す。失敗した回は、消す前に Pod・イベント・プロキシのログを残す。
#
#   tools/k8s/ci-mesh-e2e.sh <istio|linkerd> [veil のイメージ（既定 veil:musl-mesh）]
#
# 前提: docker・kind・kubectl と、istioctl か linkerd（tools/release/install-k8s-tools.sh・tools/k8s/install-mesh-tools.sh）。
# veil のイメージは先に作る:
#   docker build -f docker/Dockerfile.musl --build-arg CARGO_FEATURES=mesh-istio,mesh-linkerd,epoll,wasm -t veil:musl-mesh .
# 結果は $MESH_CI_OUT（既定 target/tmp/mesh-ci）: 回ごとのログ <mesh>-<mode>-<suite>.log、失敗した回の diag-*、まとめ summary.txt。
set -uo pipefail
export PATH="$HOME/.local/bin:$PATH"
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
MESH="${1:?istio|linkerd}"
VEIL_IMAGE="${2:-veil:musl-mesh}"
OUT="${MESH_CI_OUT:-$ROOT/target/tmp/mesh-ci}"
export KIND_CLUSTER="${KIND_CLUSTER:-mesh}"
export ISTIO_VERSION="${ISTIO_VERSION:-1.31.1}"
export VEIL_LINKERD_VERSION="${VEIL_LINKERD_VERSION:-edge-26.10.1}"
mkdir -p "$OUT"
cd "$ROOT" || exit 1

case "$MESH" in
  istio)
    SCRIPT=tools/k8s/mesh-e2e.sh; PREFIX=mesh; PROXY=istio-proxy
    docker build -q -f docker/Dockerfile.mesh-istio --build-arg VEIL_IMAGE="$VEIL_IMAGE" \
      -t "veil.local/istio-proxy:$ISTIO_VERSION" . || { echo "failed to build the Istio proxy image"; exit 1; } ;;
  linkerd)
    SCRIPT=tools/k8s/linkerd-e2e.sh; PREFIX=l5d; PROXY=linkerd-proxy
    docker build -q -f docker/Dockerfile.mesh-linkerd --build-arg VEIL_IMAGE="$VEIL_IMAGE" \
      -t "veil.local/linkerd-proxy:$VEIL_LINKERD_VERSION" . || { echo "failed to build the Linkerd proxy image"; exit 1; } ;;
  *) echo "usage: $0 <istio|linkerd> [veil image]"; exit 2 ;;
esac
if ! kind get clusters 2>/dev/null | grep -qx "$KIND_CLUSTER"; then
  kind create cluster --name "$KIND_CLUSTER" --wait 180s || exit 1
fi
kubectl config use-context "kind-$KIND_CLUSTER" >/dev/null || exit 1

# 失敗した回の名前空間（<prefix>-<mode> と、台本がそこから作る -plain・-amb・-bi・-emojivoto・-booksapp）の様子を残す
diagnose() { # diagnose <mode> <suite>
  local d="$OUT/diag-$MESH-$1-$2" ns pod
  mkdir -p "$d"
  kubectl get pods -A -o wide > "$d/pods.txt" 2>&1
  kubectl get events -A --sort-by=.lastTimestamp 2>&1 | tail -300 > "$d/events.txt"
  kubectl top nodes > "$d/top.txt" 2>&1 || true
  kubectl get cm -A -o jsonpath='{range .items[*]}{.metadata.namespace}/{.metadata.name} {.data}{"\n"}{end}' 2>/dev/null \
    | grep "/istio-ca-crl " | cut -c1-300 > "$d/crl-configmaps.txt"
  for ns in $(kubectl get ns -o name 2>/dev/null | sed 's|^namespace/||' | grep -E "^$PREFIX-$1(-|$)"); do
    kubectl -n "$ns" describe pods > "$d/describe-$ns.txt" 2>&1
    for pod in $(kubectl -n "$ns" get pods -o name 2>/dev/null | sed 's|^pod/||'); do
      kubectl -n "$ns" logs "$pod" -c "$PROXY" --tail=400 > "$d/proxy-$ns-$pod.log" 2>&1
      kubectl -n "$ns" logs "$pod" -c "$PROXY" --previous --tail=200 > "$d/proxy-prev-$ns-$pod.log" 2>/dev/null \
        || rm -f "$d/proxy-prev-$ns-$pod.log"
    done
  done
}

RC=0
: > "$OUT/summary.txt"
run() { # run <mode> <suite>
  local log="$OUT/$MESH-$1-$2.log" st line
  echo "::group::$MESH $1 $2"
  # --keep: 失敗したときに Pod を読めるよう、台本には消させない（下で消す）
  "$SCRIPT" "$1" "$2" --keep 2>&1 | tee "$log"
  st=${PIPESTATUS[0]}
  echo "::endgroup::"
  line="$(grep -E "^== $1/$2: pass=" "$log" | tail -1)"
  # 終了コードだけでなく、通った確かめが 1 件以上あることを見る（0 件のまま緑にしない）
  if [ "$st" = 0 ] && echo "$line" | grep -Eq 'pass=[1-9][0-9]* ALL OK$'; then
    echo "$MESH $1/$2: ${line#== }" | tee -a "$OUT/summary.txt"
  else
    RC=1
    echo "$MESH $1/$2: FAILED (exit $st) ${line#== }" | tee -a "$OUT/summary.txt"
    grep -E "^  FAIL " "$log" | sed 's/^/    /' | tee -a "$OUT/summary.txt"
    diagnose "$1" "$2"
  fi
  kubectl get ns -o name 2>/dev/null | sed 's|^namespace/||' | grep -E "^$PREFIX-$1(-|$)" \
    | xargs -r kubectl delete ns --wait=false >/dev/null 2>&1
}

run veil all
run mixed smoke
echo "== $MESH: $([ $RC = 0 ] && echo ALL OK || echo FAILED)" | tee -a "$OUT/summary.txt"
exit $RC
