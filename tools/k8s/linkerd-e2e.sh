#!/usr/bin/env bash
# Linkerd のサイドカー（linkerd2-proxy）を veil にした E2E（F-223・F-225）。kind の上の Linkerd（制御プレーンは本家）で
# 本家の linkerd2-proxy の Pod と veil の Pod を動かし、Linkerd のタスクを試す。
#
#   tools/k8s/linkerd-e2e.sh <stock|veil|mixed> <smoke|tasks|ops|outage|certs|viz|egress|all> [--keep]
#   tools/k8s/linkerd-e2e.sh veil fixtures [--keep]
#
#   fixtures: policy と destination の制御プレーンの応答を控えとして保存する（tests/fixtures/linkerd/<版>/。all には入らない。
#             保存先の根は MESH_FIXTURES_OUT）
#   outage: ポリシーの制御プレーン（linkerd-destination）を 0 台にして、戻す。client のプロキシが veil の時だけ
#   egress: EgressNetwork の Deny と、HTTPRoute・TLSRoute の hostnames。クラスタの外の宛先は docker の内部ネットワークに作る
#
#   stock: 全 Pod が本家の linkerd2-proxy（台本の正しさの確認）
#   veil:  全 Pod が veil
#   mixed: whoami・client2 が veil、fortio・client が本家（veil ⇄ 本家の両方向）
#
# 前提: kind・kubectl・linkerd（CLI）。veil のイメージ（既定 veil.local/linkerd-proxy:<ver>）は
# docker/Dockerfile.mesh-linkerd で作る（`config.linkerd.io/proxy-image` の注釈で注入する）。
set -uo pipefail
export PATH="$HOME/.local/bin:$PATH"
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
mkdir -p "$ROOT/target/tmp"
export TMPDIR="$ROOT/target/tmp"
MODE="${1:-veil}"
SUITE="${2:-smoke}"
KEEP="${3:-}"
CLUSTER="${KIND_CLUSTER:-mesh}"
VEIL_IMAGE="${VEIL_LINKERD_IMAGE:-veil.local/linkerd-proxy}"
VEIL_VERSION="${VEIL_LINKERD_VERSION:-edge-26.10.1}"
NS="l5d-$MODE"
PASS=0
FAIL=0
# fixtures: veil が制御プレーンの応答を保存する先。ルートのファイルシステムは読み取り専用で、書けるのは identity の
# ボリュームだけ（秘密鍵も在るので、取り出すのはこのサブディレクトリだけ）
RECORD_DIR=/var/run/linkerd/identity/end-entity/veil-record

ok()   { echo "  ok   $*"; PASS=$((PASS+1)); }
bad()  { echo "  FAIL $*"; FAIL=1; }
log()  { echo "== $*"; }
# B-750: Gateway API の CRD が API に載る（Established）まで待つ。`kubectl apply` は CRD の登録を待たないので、直後に
# その種類の資源を作ると「no matches for kind "HTTPRoute"」で落ちることがある（既に載っていれば、すぐ戻る）
gateway_api_crds_ready() {
  kubectl wait --for=condition=Established --timeout=120s \
    crd/gatewayclasses.gateway.networking.k8s.io crd/gateways.gateway.networking.k8s.io \
    crd/httproutes.gateway.networking.k8s.io >/dev/null 2>&1 \
    || echo "  warn Gateway API CRDs are not established after 120s" >&2
}
retry() { # retry <seconds> <command...>
  local t="$1"; shift
  local end=$((SECONDS + t))
  while [ $SECONDS -lt $end ]; do "$@" && return 0; sleep 2; done
  return 1
}

ensure_cluster() {
  kubectl config use-context "kind-$CLUSTER" >/dev/null || exit 1
  if ! kubectl get ns linkerd >/dev/null 2>&1; then
    log "Linkerd を導入"
    if ! kubectl get crd httproutes.gateway.networking.k8s.io >/dev/null 2>&1; then
      kubectl apply -f https://github.com/kubernetes-sigs/gateway-api/releases/download/v1.2.1/standard-install.yaml >/dev/null 2>&1
    fi
    gateway_api_crds_ready
    linkerd install --crds | kubectl apply -f - >/dev/null || exit 1
    linkerd install | kubectl apply -f - >/dev/null || exit 1
  fi
  kubectl -n linkerd rollout status deploy --timeout=300s >/dev/null
  for img in fortio/fortio:latest traefik/whoami:latest curlimages/curl:latest hashicorp/http-echo:latest; do
    docker image inspect "$img" >/dev/null 2>&1 || docker pull -q "$img" >/dev/null
    kind load docker-image --name "$CLUSTER" "$img" >/dev/null 2>&1
  done
  if [ "$MODE" != stock ]; then
    kind load docker-image --name "$CLUSTER" "$VEIL_IMAGE:$VEIL_VERSION" >/dev/null 2>&1 || { echo "failed to load $VEIL_IMAGE:$VEIL_VERSION"; exit 1; }
  fi
}

# proxy_ann <role>: veil にするワークロードだけ注釈を付ける
proxy_ann() {
  local veil="config.linkerd.io/proxy-image: $VEIL_IMAGE, config.linkerd.io/proxy-version: $VEIL_VERSION, config.linkerd.io/image-pull-policy: IfNotPresent"
  case "$MODE" in
    veil) echo "$veil" ;;
    mixed) case "$1" in whoami|client2) echo "$veil" ;; *) echo "linkerd.io/inject: enabled" ;; esac ;;
    *) echo "linkerd.io/inject: enabled" ;;
  esac
}

deploy() {
  log "deploy ($MODE)"
  # 前回の後片付け（--wait=false の削除）が終わるのを待つ
  kubectl wait --for=delete ns/"$NS" ns/"$NS-plain" --timeout=300s >/dev/null 2>&1
  kubectl create ns "$NS" >/dev/null 2>&1
  kubectl annotate ns "$NS" linkerd.io/inject=enabled --overwrite >/dev/null
  kubectl create ns "$NS-plain" >/dev/null 2>&1
  cat <<EOF | kubectl -n "$NS" apply -f - >/dev/null
apiVersion: v1
kind: ServiceAccount
metadata: {name: whoami}
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: whoami}
spec:
  replicas: 1
  selector: {matchLabels: {app: whoami}}
  template:
    metadata:
      labels: {app: whoami, version: v1}
      annotations: {$(proxy_ann whoami)}
    spec:
      serviceAccountName: whoami
      containers: [{name: whoami, image: traefik/whoami:latest, imagePullPolicy: IfNotPresent}]
---
apiVersion: v1
kind: Service
metadata: {name: whoami}
spec:
  selector: {app: whoami}
  ports: [{name: http, port: 80}]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: whoami-b}
spec:
  replicas: 1
  selector: {matchLabels: {app: whoami-b}}
  template:
    metadata:
      labels: {app: whoami-b}
      annotations: {$(proxy_ann whoami)}
    spec:
      serviceAccountName: whoami
      containers: [{name: whoami, image: traefik/whoami:latest, imagePullPolicy: IfNotPresent}]
---
apiVersion: v1
kind: Service
metadata: {name: whoami-b}
spec:
  selector: {app: whoami-b}
  ports: [{name: http, port: 80}]
---
apiVersion: v1
kind: ServiceAccount
metadata: {name: fortio}
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: fortio}
spec:
  replicas: 1
  selector: {matchLabels: {app: fortio}}
  template:
    metadata:
      labels: {app: fortio}
      annotations: {$(proxy_ann fortio), config.linkerd.io/opaque-ports: "8078"}
    spec:
      serviceAccountName: fortio
      containers:
      - name: fortio
        image: fortio/fortio:latest
        imagePullPolicy: IfNotPresent
        args: ["server", "-http-port", "8080", "-grpc-port", "8079", "-tcp-port", "8078", "-redirect-port", "disabled"]
---
apiVersion: v1
kind: Service
metadata:
  name: fortio
  annotations: {config.linkerd.io/opaque-ports: "8078"}
spec:
  selector: {app: fortio}
  ports: [{name: http, port: 8080}, {name: grpc, port: 8079}, {name: tcp, port: 8078}]
---
apiVersion: v1
kind: ServiceAccount
metadata: {name: client}
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: client}
spec:
  replicas: 1
  selector: {matchLabels: {app: client}}
  template:
    metadata:
      labels: {app: client}
      annotations: {$(proxy_ann client)}
    spec:
      serviceAccountName: client
      containers:
      - {name: curl, image: curlimages/curl:latest, imagePullPolicy: IfNotPresent, command: ["sleep", "infinity"]}
      - {name: fortio, image: fortio/fortio:latest, imagePullPolicy: IfNotPresent, args: ["server", "-http-port", "18080", "-grpc-port", "disabled", "-redirect-port", "disabled"]}
---
apiVersion: v1
kind: ServiceAccount
metadata: {name: client2}
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: client2}
spec:
  replicas: 1
  selector: {matchLabels: {app: client2}}
  template:
    metadata:
      labels: {app: client2}
      annotations: {$(proxy_ann client2)}
    spec:
      serviceAccountName: client2
      containers:
      - {name: curl, image: curlimages/curl:latest, imagePullPolicy: IfNotPresent, command: ["sleep", "infinity"]}
EOF
  cat <<EOF | kubectl -n "$NS-plain" apply -f - >/dev/null
apiVersion: apps/v1
kind: Deployment
metadata: {name: plain}
spec:
  replicas: 1
  selector: {matchLabels: {app: plain}}
  template:
    metadata: {labels: {app: plain}}
    spec:
      containers: [{name: curl, image: curlimages/curl:latest, imagePullPolicy: IfNotPresent, command: ["sleep", "infinity"]}]
EOF
  kubectl -n "$NS" rollout status deploy/whoami deploy/whoami-b deploy/fortio deploy/client deploy/client2 --timeout=300s >/dev/null || {
    kubectl -n "$NS" get pods; return 1; }
  kubectl -n "$NS-plain" rollout status deploy/plain --timeout=300s >/dev/null || return 1
}

cexec()  { kubectl -n "$NS" exec deploy/client -c curl -- "$@"; }
c2exec() { kubectl -n "$NS" exec deploy/client2 -c curl -- "$@"; }
fexec()  { kubectl -n "$NS" exec deploy/client -c fortio -- "$@"; }
pexec()  { kubectl -n "$NS-plain" exec deploy/plain -c curl -- "$@"; }

is_veil() { # is_veil <deploy>
  kubectl -n "$NS" get deploy "$1" -o jsonpath='{.spec.template.metadata.annotations.config\.linkerd\.io/proxy-image}' | grep -q veil
}

smoke() {
  log "smoke ($MODE)"
  local d out
  for d in whoami fortio client client2; do
    local img
    img="$(kubectl -n "$NS" get pod -l app="$d" -o jsonpath='{.items[0].spec.initContainers[?(@.name=="linkerd-proxy")].image}{.items[0].spec.containers[?(@.name=="linkerd-proxy")].image}')"
    if is_veil "$d"; then
      case "$img" in *veil*) ok "$d proxy is veil" ;; *) bad "$d proxy should be veil: $img" ;; esac
    else
      case "$img" in *cr.l5d.io*) ok "$d proxy is linkerd2-proxy" ;; *) bad "$d proxy should be linkerd2-proxy: $img" ;; esac
    fi
  done
  if retry 60 sh -c "kubectl -n $NS exec deploy/client -c curl -- curl -s -m 5 http://whoami/ | grep -q '^Hostname: whoami'"; then ok "client -> whoami HTTP/1.1"; else bad "client -> whoami"; fi
  out="$(cexec curl -s -m 10 http://whoami/)" || true
  if echo "$out" | grep -qi "^L5d-Client-Id: client.$NS.serviceaccount.identity.linkerd.cluster.local"; then ok "automatic mTLS (l5d-client-id = client)"; else bad "mTLS client id: $(echo "$out" | grep -i l5d)"; fi
  out="$(c2exec curl -s -m 10 http://whoami/)" || true
  if echo "$out" | grep -qi "^L5d-Client-Id: client2.$NS.serviceaccount"; then ok "client2 -> whoami (mTLS, client2 identity)"; else bad "client2: $(echo "$out" | head -3)"; fi
  out="$(cexec sh -c 'head -c 300000 /dev/zero | tr "\0" a > /tmp/body; curl -s -m 20 -o /dev/null -w "%{http_code}" -X POST --data-binary @/tmp/body http://fortio:8080/echo')" || true
  if [ "$out" = 200 ]; then ok "POST 300KB"; else bad "POST 300KB: $out"; fi
  out="$(cexec curl -s -m 10 -H 'Transfer-Encoding: chunked' -d 'hello chunked' http://fortio:8080/echo)" || true
  if [ "$out" = "hello chunked" ]; then ok "chunked request body"; else bad "chunked: $out"; fi
  out="$(fexec fortio load -h2 -n 5 -qps 0 -loglevel Error http://fortio:8080/echo 2>&1)" || true
  if echo "$out" | grep -q "Code 200 : 5"; then ok "h2c (prior knowledge)"; else bad "h2c: $(echo "$out" | tail -3)"; fi
  out="$(fexec fortio load -grpc -ping -n 5 -qps 0 -loglevel Error fortio:8079 2>&1)" || true
  if echo "$out" | grep -q "SERVING : 5"; then ok "gRPC"; else bad "gRPC: $(echo "$out" | tail -3)"; fi
  out="$(fexec fortio load -n 3 -qps 0 -loglevel Error tcp://fortio:8078 2>&1)" || true
  if echo "$out" | grep -qE "Total Bytes sent: [1-9]|Total Bytes received: [1-9]|tcp OK : 3"; then ok "opaque TCP (opaque-ports)"; else bad "opaque TCP: $(echo "$out" | tail -3)"; fi
  out="$(pexec curl -s -m 10 -o /dev/null -w '%{http_code}' "http://whoami.$NS/")" || true
  if [ "$out" = 200 ]; then ok "unmeshed client -> meshed whoami (all-unauthenticated)"; else bad "unmeshed -> whoami: $out"; fi
  out="$(linkerd check --proxy -n "$NS" 2>&1)" || true
  if echo "$out" | grep -q "^×"; then bad "linkerd check --proxy: $(echo "$out" | grep -A2 '^×' | head -6)"; else ok "linkerd check --proxy (no errors)"; fi
}

tasks() {
  log "tasks ($MODE)"
  local out i n
  # Traffic split（HTTPRoute の parentRef が Service）: 全部 whoami-b へ
  cat <<EOF | kubectl -n "$NS" apply -f - >/dev/null
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: split}
spec:
  parentRefs: [{name: whoami, kind: Service, group: "", port: 80}]
  rules:
  - matches: [{headers: [{name: x-canary, value: "1"}]}]
    backendRefs: [{name: whoami-b, port: 80}]
  - backendRefs: [{name: whoami, port: 80, weight: 0}, {name: whoami-b, port: 80, weight: 100}]
EOF
  if retry 60 sh -c "kubectl -n $NS exec deploy/client -c curl -- curl -s -m 5 http://whoami/ | grep -q '^Hostname: whoami-b'"; then ok "traffic split (weight 0/100 -> whoami-b)"; else bad "traffic split"; fi
  out="$(cexec curl -s -m 5 -H 'x-canary: 1' http://whoami/)" || true
  if echo "$out" | grep -q '^Hostname: whoami-b'; then ok "HTTPRoute header match"; else bad "header match"; fi
  kubectl -n "$NS" delete httproutes.gateway.networking.k8s.io split >/dev/null
  # backendRef の段のヘッダの操作（B-1272）。whoami は届いた要求のヘッダを本文に返す
  cat <<EOF | kubectl -n "$NS" apply -f - >/dev/null
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: backend-headers}
spec:
  parentRefs: [{name: whoami, kind: Service, group: "", port: 80}]
  rules:
  - backendRefs:
    - name: whoami
      port: 80
      filters:
      - type: RequestHeaderModifier
        requestHeaderModifier: {set: [{name: x-veil-backend, value: v1}], remove: [x-debug]}
EOF
  if retry 60 sh -c "out=\$(kubectl -n $NS exec deploy/client -c curl -- curl -s -m 5 -H 'x-debug: 1' http://whoami/) && echo \"\$out\" | grep -qi '^X-Veil-Backend: v1' && ! echo \"\$out\" | grep -qi '^X-Debug:'"; then ok "backendRef header modifier (set and remove)"; else bad "backendRef header modifier: $(cexec curl -s -m 5 -H 'x-debug: 1' http://whoami/ | head -20)"; fi
  kubectl -n "$NS" delete httproutes.gateway.networking.k8s.io backend-headers >/dev/null
  # Timeouts（HTTPRoute の timeouts.request）
  cat <<EOF | kubectl -n "$NS" apply -f - >/dev/null
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: fortio-timeout}
spec:
  parentRefs: [{name: fortio, kind: Service, group: "", port: 8080}]
  rules:
  - matches: [{path: {type: PathPrefix, value: /echo}}]
    timeouts: {request: 1s}
    backendRefs: [{name: fortio, port: 8080}]
EOF
  if retry 60 sh -c "kubectl -n $NS exec deploy/client -c curl -- curl -s -m 10 -o /dev/null -w '%{http_code}' 'http://fortio:8080/echo?delay=3s' | grep -q 504"; then ok "request timeout 1s -> 504"; else bad "timeout: $(cexec curl -s -m 10 -o /dev/null -w '%{http_code}' 'http://fortio:8080/echo?delay=3s')"; fi
  out="$(cexec curl -s -m 10 -o /dev/null -w '%{http_code}' 'http://fortio:8080/echo?delay=100ms')" || true
  if [ "$out" = 200 ]; then ok "fast request within the timeout -> 200"; else bad "timeout fast: $out"; fi
  kubectl -n "$NS" delete httproutes.gateway.networking.k8s.io fortio-timeout >/dev/null
  # Retries（HTTPRoute の注釈 retry.linkerd.io/http）: 50% で 503 を返す宛先が、リトライで概ね成功する
  cat <<EOF | kubectl -n "$NS" apply -f - >/dev/null
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata:
  name: fortio-retry
  annotations: {retry.linkerd.io/http: "5xx", retry.linkerd.io/limit: "4"}
spec:
  parentRefs: [{name: fortio, kind: Service, group: "", port: 8080}]
  rules:
  - backendRefs: [{name: fortio, port: 8080}]
EOF
  sleep 8
  n=0
  for i in $(seq 30); do
    out="$(cexec curl -s -m 10 -o /dev/null -w '%{http_code}' 'http://fortio:8080/echo?status=503:50')" || true
    [ "$out" = 200 ] && n=$((n+1))
  done
  if [ "$n" -ge 26 ]; then ok "retries on 5xx ($n/30 succeeded at 50% failure)"; else bad "retries: $n/30"; fi
  kubectl -n "$NS" delete httproutes.gateway.networking.k8s.io fortio-retry >/dev/null
  # Restricting access（Server + MeshTLSAuthentication + AuthorizationPolicy）: client だけ許可
  cat <<EOF | kubectl -n "$NS" apply -f - >/dev/null
apiVersion: policy.linkerd.io/v1beta3
kind: Server
metadata: {name: whoami-http}
spec:
  podSelector: {matchLabels: {app: whoami}}
  port: 80
  proxyProtocol: HTTP/1
---
apiVersion: policy.linkerd.io/v1alpha1
kind: MeshTLSAuthentication
metadata: {name: client-only}
spec:
  identities: ["client.$NS.serviceaccount.identity.linkerd.cluster.local"]
---
apiVersion: policy.linkerd.io/v1alpha1
kind: AuthorizationPolicy
metadata: {name: whoami-client}
spec:
  targetRef: {group: policy.linkerd.io, kind: Server, name: whoami-http}
  requiredAuthenticationRefs: [{name: client-only, kind: MeshTLSAuthentication, group: policy.linkerd.io}]
EOF
  # B-848: Server だけが反映されて AuthorizationPolicy がまだだと、client も 403 になる（Server は許可が無ければ拒む）。
  # client2 の 403 だけで先へ進まず、3 者の結果がそろうまでを 1 回分として待つ
  local az_c2="" az_c="" az_p=""
  authz_converged() {
    az_c2="$(c2exec curl -s -m 5 -o /dev/null -w '%{http_code}' http://whoami/ 2>/dev/null)" || true
    az_c="$(cexec curl -s -m 10 -o /dev/null -w '%{http_code}' http://whoami/ 2>/dev/null)" || true
    az_p="$(pexec curl -s -m 10 -o /dev/null -w '%{http_code}' "http://whoami.$NS/" 2>/dev/null)" || true
    [ "$az_c2" = 403 ] && [ "$az_c" = 200 ] && [ "$az_p" = 403 ]
  }
  retry 60 authz_converged || true
  if [ "$az_c2" = 403 ]; then ok "AuthorizationPolicy denies client2 (403)"; else bad "authz client2: $az_c2"; fi
  if [ "$az_c" = 200 ]; then ok "AuthorizationPolicy allows client"; else bad "authz client: $az_c"; fi
  if [ "$az_p" = 403 ]; then ok "AuthorizationPolicy denies unmeshed (403)"; else bad "authz unmeshed: $az_p"; fi
  # Per-route policy（Server を parentRef にした HTTPRoute + ルート単位の AuthorizationPolicy）
  cat <<EOF | kubectl -n "$NS" apply -f - >/dev/null
apiVersion: policy.linkerd.io/v1beta3
kind: HTTPRoute
metadata: {name: whoami-app}
spec:
  parentRefs: [{name: whoami-http, kind: Server, group: policy.linkerd.io}]
  rules:
  - matches: [{path: {type: PathPrefix, value: /app}}]
---
apiVersion: policy.linkerd.io/v1alpha1
kind: AuthorizationPolicy
metadata: {name: whoami-app-client2}
spec:
  targetRef: {group: policy.linkerd.io, kind: HTTPRoute, name: whoami-app}
  requiredAuthenticationRefs: [{name: client2-only, kind: MeshTLSAuthentication, group: policy.linkerd.io}]
---
apiVersion: policy.linkerd.io/v1alpha1
kind: MeshTLSAuthentication
metadata: {name: client2-only}
spec:
  identities: ["client2.$NS.serviceaccount.identity.linkerd.cluster.local"]
EOF
  if retry 60 sh -c "kubectl -n $NS exec deploy/client2 -c curl -- curl -s -m 5 -o /dev/null -w '%{http_code}' http://whoami/app | grep -q 200"; then ok "per-route policy allows client2 on /app"; else bad "per-route /app client2: $(c2exec curl -s -m 5 -o /dev/null -w '%{http_code}' http://whoami/app)"; fi
  out="$(c2exec curl -s -m 10 -o /dev/null -w '%{http_code}' http://whoami/other)" || true
  if [ "$out" = 404 ]; then ok "per-route policy: unmatched route -> 404"; else bad "per-route /other: $out"; fi
  kubectl -n "$NS" delete authorizationpolicy.policy.linkerd.io whoami-client whoami-app-client2 >/dev/null 2>&1
  kubectl -n "$NS" delete httproute.policy.linkerd.io whoami-app >/dev/null 2>&1
  kubectl -n "$NS" delete meshtlsauthentication client-only client2-only >/dev/null 2>&1
  kubectl -n "$NS" delete servers.policy.linkerd.io whoami-http >/dev/null 2>&1
  retry 60 sh -c "kubectl -n $NS exec deploy/client2 -c curl -- curl -s -m 5 -o /dev/null -w '%{http_code}' http://whoami/ | grep -q 200" || true
  # HTTP と宣言したポートは HTTP だけを通す（B-1164）。fortio の TCP のエコーのポートを HTTP/1 と宣言すると届かず、opaque に
  # 変えると（認可は同じ all-unauthenticated のまま）届く。受ける側が veil の時だけ
  if is_veil fortio; then
    # 出力は out に残す。pipefail の下で grep -q へ直に流すと、当たった時に kubectl が SIGPIPE で落ちて偽になる
    # 届く = 全部の呼び出しが成功。呼び出しの回数は `-n` の値と一致しないので、固定しない
    tcp_echo() { out="$(fexec fortio load -n 3 -qps 0 -loglevel Error tcp://fortio:8078 2>&1)" || true; echo "$out" | grep -qE "tcp OK : [1-9][0-9]* \(100\.0 %\)"; }
    # 届かない = fortio が走った（`All done` の行が在る）上で、成功した接続が 1 本も無い（`tcp OK` の行が無い）。kubectl の失敗は数えない
    tcp_closed() { local i; for i in 1 2 3; do tcp_echo || true; if [[ $out != *"All done"* || $out == *"tcp OK"* ]]; then return 1; fi; done; }
    if retry 60 tcp_echo; then
      ok "TCP echo before the port is declared as HTTP"
      cat <<EOF | kubectl -n "$NS" apply -f - >/dev/null
apiVersion: policy.linkerd.io/v1beta3
kind: Server
metadata: {name: fortio-echo}
spec:
  podSelector: {matchLabels: {app: fortio}}
  port: 8078
  proxyProtocol: HTTP/1
  accessPolicy: all-unauthenticated
EOF
      if retry 60 tcp_closed; then ok "a port declared as HTTP/1 does not relay other protocols"; else bad "a port declared as HTTP/1 relayed a TCP echo or fortio did not run: $(echo "$out" | tail -5)"; fi
      kubectl -n "$NS" patch servers.policy.linkerd.io fortio-echo --type merge -p '{"spec":{"proxyProtocol":"opaque"}}' >/dev/null
      if retry 60 tcp_echo; then ok "the same port declared as opaque relays them"; else bad "the port declared as opaque does not relay a TCP echo: $(echo "$out" | tail -3)"; fi
      kubectl -n "$NS" delete servers.policy.linkerd.io fortio-echo >/dev/null 2>&1
    else
      bad "TCP echo before the port is declared as HTTP: $(echo "$out" | tail -3)"
    fi
  fi
  # Circuit breaking（failure accrual）: 2 つのエンドポイントのうち常に 500 を返す方を外す
  cat <<EOF | kubectl -n "$NS" apply -f - >/dev/null
apiVersion: apps/v1
kind: Deployment
metadata: {name: echo-good}
spec:
  selector: {matchLabels: {app: echo, role: good}}
  template:
    metadata:
      labels: {app: echo, role: good}
      annotations: {$(proxy_ann whoami)}
    spec:
      containers: [{name: echo, image: hashicorp/http-echo:latest, imagePullPolicy: IfNotPresent, args: ["-listen=:5678", "-text=good"]}]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: echo-bad}
spec:
  selector: {matchLabels: {app: echo, role: bad}}
  template:
    metadata:
      labels: {app: echo, role: bad}
      annotations: {$(proxy_ann whoami)}
    spec:
      containers: [{name: echo, image: hashicorp/http-echo:latest, imagePullPolicy: IfNotPresent, args: ["-listen=:5678", "-text=bad", "-status-code=500"]}]
---
apiVersion: v1
kind: Service
metadata:
  name: echo
  annotations: {balancer.linkerd.io/failure-accrual: consecutive, balancer.linkerd.io/failure-accrual-consecutive-max-failures: "3", balancer.linkerd.io/failure-accrual-consecutive-min-penalty: "30s"}
spec:
  selector: {app: echo}
  ports: [{name: http, port: 80, targetPort: 5678}]
EOF
  kubectl -n "$NS" rollout status deploy/echo-good deploy/echo-bad --timeout=240s >/dev/null || bad "echo deploy"
  # 失敗する方が外れるまで待つ: 失敗する方の応答（500）を 1 回以上見た後に 15 回続けて 200（30 秒まで）。決まった回数の
  # 慣らしは、クライアントのプロキシの釣り合わせが失敗する方を数える前に終わり得る（宛先の最初の更新に失敗する方が
  # まだ無い・ポリシーの購読が遅れて元の宛先へそのまま送った、など。B-710）。失敗する方に届いたと言えるのは 500
  # だけ（接続の失敗〈000〉・プロキシの 502/503 などは届いた証にならないので別に数える）。500 を一度も見なければ
  # 確かめていないので落とす
  local seen=0 other=0 run=0 tries=0 last500=0 end=$((SECONDS + 30))
  while [ $SECONDS -lt $end ]; do
    tries=$((tries+1))
    out="$(cexec curl -s -m 5 -o /dev/null -w '%{http_code}' http://echo/)" || true
    case "$out" in
      200) run=$((run+1)) ;;
      500) seen=$((seen+1)); run=0; last500=$SECONDS ;;
      *) other=$((other+1)); run=0 ;;
    esac
    [ $seen -ge 1 ] && [ $run -ge 15 ] && break
  done
  n=0
  for i in $(seq 20); do
    out="$(cexec curl -s -m 5 -o /dev/null -w '%{http_code}' http://echo/)" || true
    [ "$out" = 200 ] && n=$((n+1))
    [ "$out" = 500 ] && last500=$SECONDS
  done
  local warm="warm-up: $tries requests, $seen from the failing endpoint (500), $other other"
  if [ "$seen" -eq 0 ]; then
    bad "failure accrual: the failing endpoint was never reached ($warm)"
  elif [ "$n" -ge 18 ]; then
    ok "failure accrual ejects the failing endpoint ($n/20 ok; $warm)"
    # B-728: 罰（min-penalty 30 秒と、既定の jitter-ratio 0.5 のゆらぎで 30〜45 秒。最後の 500 が外した失敗）が明けると、
    # 失敗する方へは探りの 1 要求だけが届き、その失敗で次の罰（倍。既定の max-penalty の 60 秒）に入る。直す前は罰の後に
    # 全部の要求の候補へ戻し、max-failures の 3 回の失敗をまた客へ返した。眠って待たず、1 秒ごとに送って 500 を待つ
    # （90 秒まで）
    local waited=-1 after=0 after_ok=0
    end=$((last500 + 90))
    while [ $SECONDS -lt $end ]; do
      out="$(cexec curl -s -m 5 -o /dev/null -w '%{http_code}' http://echo/)" || true
      if [ "$out" = 500 ]; then waited=$((SECONDS - last500)); break; fi
      sleep 1
    done
    for i in $(seq 20); do
      out="$(cexec curl -s -m 5 -o /dev/null -w '%{http_code}' http://echo/)" || true
      case "$out" in
        500) after=$((after+1)) ;;
        200) after_ok=$((after_ok+1)) ;;
      esac
    done
    if [ $waited -lt 0 ]; then
      bad "failure accrual: no probe reached the failing endpoint within 90 s of the ejection"
    elif [ $waited -lt 28 ]; then
      bad "failure accrual: the failing endpoint got a request ${waited}s after the ejection (min-penalty 30s)"
    elif [ $after -eq 0 ] && [ $after_ok -ge 18 ]; then
      ok "failure accrual: one probe ${waited}s after the ejection, none of the next 20 requests reach the failing endpoint ($after_ok/20 ok)"
    else
      bad "failure accrual: of the 20 requests after the failed probe, $after got 500 (want 0) and $after_ok got 200 (want at least 18)"
    fi
  else
    bad "failure accrual: $n/20 ($warm)"
    # 後から原因を分けるための材料（クライアントのプロキシの再起動・宛先に失敗する方が載ったか・プロキシのログ）
    kubectl -n "$NS" get pods -l app=client -o wide 2>&1 | sed 's/^/      /'
    kubectl -n "$NS" get endpointslices -l kubernetes.io/service-name=echo -o wide 2>&1 | sed 's/^/      /'
    kubectl -n "$NS" logs deploy/client -c linkerd-proxy --tail=40 2>&1 | sed 's/^/      /'
  fi
  kubectl -n "$NS" delete deploy echo-good echo-bad >/dev/null 2>&1
  kubectl -n "$NS" delete svc echo >/dev/null 2>&1
}

ops() {
  log "ops ($MODE)"
  local out
  # 制御プレーンの再起動: 既存の接続・新しい要求が続く
  kubectl -n linkerd rollout restart deploy/linkerd-destination deploy/linkerd-identity >/dev/null
  kubectl -n linkerd rollout status deploy/linkerd-destination deploy/linkerd-identity --timeout=300s >/dev/null
  if retry 90 sh -c "kubectl -n $NS exec deploy/client -c curl -- curl -s -m 5 http://whoami/ | grep -q '^Hostname: whoami'"; then ok "traffic continues after the control plane restarts"; else bad "after control plane restart"; fi
  # 新しい Pod が（再起動後の制御プレーンから）証明書を受け取れる
  kubectl -n "$NS" rollout restart deploy/whoami >/dev/null
  if kubectl -n "$NS" rollout status deploy/whoami --timeout=240s >/dev/null; then ok "new pod becomes ready (certified)"; else bad "new pod not ready"; fi
  if retry 60 sh -c "kubectl -n $NS exec deploy/client -c curl -- curl -s -m 5 http://whoami/ | grep -q '^L5d-Client-Id: client'"; then ok "mTLS to the new pod"; else bad "mTLS to new pod"; fi
  # SIGTERM: Pod の削除が猶予内に終わる
  local start=$SECONDS
  kubectl -n "$NS" delete pod -l app=client2 --wait=true --timeout=90s >/dev/null 2>&1
  if [ $((SECONDS - start)) -lt 60 ]; then ok "pod terminates promptly on SIGTERM ($((SECONDS - start))s)"; else bad "pod termination took $((SECONDS - start))s"; fi
  out="$(kubectl -n "$NS" exec deploy/whoami -c linkerd-proxy -- /usr/lib/linkerd/linkerd2-proxy --version 2>/dev/null || true)"
  case "$out" in *veil*) is_veil whoami && ok "linkerd2-proxy --version reports veil" ;; esac
}

# ---------------------------------------------------------------------------
# outage: ポリシーの制御プレーンに届かない間の outbound（B-1151）
# ---------------------------------------------------------------------------

policy_gone() {
  local pods
  pods="$(kubectl -n linkerd get pod -l linkerd.io/control-plane-component=destination -o name)" && [ -z "$pods" ]
}
policy_down() {
  # 0 台のまま残っていた時（前の回の中断）は 1 台に戻す
  OUTAGE_REPLICAS="$(kubectl -n linkerd get deploy/linkerd-destination -o jsonpath='{.spec.replicas}')"
  case "$OUTAGE_REPLICAS" in ''|0) OUTAGE_REPLICAS=1 ;; esac
  # 途中で止められても、制御プレーンを 0 台のまま残さない
  trap policy_up EXIT
  kubectl -n linkerd scale deploy/linkerd-destination --replicas=0 >/dev/null || return 1
  retry 120 policy_gone
}
policy_up() {
  trap - EXIT
  kubectl -n linkerd scale deploy/linkerd-destination --replicas="$OUTAGE_REPLICAS" >/dev/null \
    && kubectl -n linkerd rollout status deploy/linkerd-destination --timeout=300s >/dev/null
}

# outage_get <cexec|pexec> <host>: 応答の HTTP の状態と、curl の終了コード（52・56 = 応答の無いまま閉じられた）
outage_get() {
  "$1" sh -c "curl -s -m 10 -o /dev/null -w '%{http_code}' http://$2/; echo \" rc=\$?\"" 2>/dev/null
}
outage_is() { [ "$(outage_get "$1" "$2")" = "$3" ]; } # outage_is <cexec|pexec> <host> <want>
# outage_mtls <host>: client からの要求が、client の ID の mTLS で届く
outage_mtls() { cexec curl -s -m 10 "http://$1/" 2>/dev/null | grep -i "^L5d-Client-Id: client.$NS.serviceaccount" >/dev/null; }

outage() {
  log "outage ($MODE)"
  if ! is_veil client; then echo "  skip outage: the client's proxy is not veil"; return; fi
  local i out n
  # outage-new は、制御プレーンが落ちるまで client から 1 度も繋がない宛先（ClusterIP が別なので、購読も別）。中身は whoami と同じ
  cat <<EOF | kubectl -n "$NS" apply -f - >/dev/null
apiVersion: v1
kind: Service
metadata: {name: outage-new}
spec:
  selector: {app: whoami}
  ports: [{name: http, port: 80}]
EOF
  if retry 60 outage_mtls whoami && retry 60 outage_is pexec "outage-new.$NS" "200 rc=0"; then
    if policy_down; then
      # 対照: 宛先とその経路は生きている（下の失敗が、宛先の不調ではない事）
      out="$(outage_get pexec "outage-new.$NS")"
      if [ "$out" = "200 rc=0" ]; then ok "outage: the new destination answers a pod outside the mesh"; else bad "outage: the new destination from outside the mesh: $out"; fi
      n=0
      for i in 1 2 3; do
        out="$(outage_get cexec outage-new)"
        case "$out" in "000 rc=52"|"000 rc=56") n=$((n+1)) ;; *) echo "      attempt $i: $out" ;; esac
      done
      if [ $n = 3 ]; then ok "outage: connections to a new destination are closed, not sent in plaintext"; else bad "outage: $n/3 connections to a new destination were closed"; fi
      n=0
      for i in 1 2 3 4 5; do outage_mtls whoami && n=$((n+1)); done
      if [ $n = 5 ]; then ok "outage: a known destination keeps working with mTLS"; else bad "outage: known destination: $n/5"; fi
    else
      bad "outage: linkerd-destination did not scale down"
    fi
    if policy_up; then ok "outage: linkerd-destination is back"; else bad "outage: linkerd-destination did not come back"; fi
    if retry 90 outage_mtls outage-new; then ok "outage: the new destination works with mTLS once its policy arrives"; else bad "outage: new destination after the outage: $(outage_get cexec outage-new)"; fi
  else
    bad "outage: the destinations do not answer before the outage"
  fi
  kubectl -n "$NS" delete svc outage-new >/dev/null 2>&1
  outage_first_request
}

# 起動の直後の outbound: アプリが起動と同時に送り始め、最初に 200 で返った応答を残す。whoami は受けた要求のヘッダを返すので、
# 自分の ID が無ければ、ポリシーより先に平文で出ていた
outage_first_request() {
  local out=""
  cat <<EOF | kubectl -n "$NS" apply -f - >/dev/null
apiVersion: v1
kind: Pod
metadata:
  name: outage-first
  annotations: {$(proxy_ann client)}
spec:
  serviceAccountName: client
  terminationGracePeriodSeconds: 1
  containers:
  - name: curl
    image: curlimages/curl:latest
    imagePullPolicy: IfNotPresent
    command: ["sh", "-c", "n=1; until curl -sf -m 10 -o /tmp/body http://whoami/; do n=\$((n+1)); sleep 0.2; done; echo attempt \$n; cat /tmp/body; echo end-of-body; exec sleep 3600"]
EOF
  first_done() { out="$(kubectl -n "$NS" logs outage-first -c curl 2>/dev/null)" && echo "$out" | grep end-of-body >/dev/null; }
  retry 120 first_done || true
  if echo "$out" | grep -i "^L5d-Client-Id: client.$NS.serviceaccount" >/dev/null; then
    ok "the first answered request of a new pod went out with mTLS ($(echo "$out" | head -1))"
  else
    bad "the first answered request of a new pod: $(echo "$out" | head -5)"
    kubectl -n "$NS" get pod outage-first -o wide 2>&1 | sed 's/^/      /'
    kubectl -n "$NS" logs outage-first -c linkerd-proxy --tail=20 2>&1 | sed 's/^/      /'
  fi
  kubectl -n "$NS" delete pod outage-first --wait=false >/dev/null 2>&1
}

# viz の確認（emojivoto・booksapp。linkerd viz stat / edges / tap / top）
viz() {
  log "viz ($MODE)"
  if ! kubectl get ns linkerd-viz >/dev/null 2>&1; then
    linkerd viz install | kubectl apply -f - >/dev/null || { bad "viz install"; return; }
  fi
  kubectl -n linkerd-viz rollout status deploy --timeout=300s >/dev/null
  local img app ns
  for img in ghcr.io/buoyantio/emojivoto-emoji-svc:v11 ghcr.io/buoyantio/emojivoto-web:v11 ghcr.io/buoyantio/emojivoto-voting-svc:v11 \
             ghcr.io/buoyantio/booksapp:v0.0.5 ghcr.io/buoyantio/booksapp-traffic:v0.0.3; do
    docker image inspect "$img" >/dev/null 2>&1 || docker pull -q "$img" >/dev/null
    kind load docker-image --name "$CLUSTER" "$img" >/dev/null 2>&1
  done
  curl -sL -m 30 https://run.linkerd.io/emojivoto.yml -o "$TMPDIR/emojivoto.yml"
  curl -sL -m 30 https://run.linkerd.io/booksapp.yml -o "$TMPDIR/booksapp.yml"
  for app in emojivoto booksapp; do
    ns="$NS-$app"
    kubectl create ns "$ns" >/dev/null 2>&1
    # emojivoto は名前空間を名前で参照するので置き換える。veil の注入は mode に従う
    # （mixed は emojivoto の web・emoji と booksapp の webapp・books を veil）
    sed -e "s/emojivoto:/$ns:/g; s/^  namespace: emojivoto$/  namespace: $ns/; /^kind: Namespace/,/^---/d" "$TMPDIR/$app.yml" > "$TMPDIR/$app-$MODE.yml"
    case "$MODE" in
      stock) linkerd inject "$TMPDIR/$app-$MODE.yml" ;;
      veil) linkerd inject --proxy-image "$VEIL_IMAGE" --proxy-version "$VEIL_VERSION" --image-pull-policy IfNotPresent "$TMPDIR/$app-$MODE.yml" ;;
      mixed) linkerd inject "$TMPDIR/$app-$MODE.yml" | python3 -c '
import sys, yaml
docs = [d for d in yaml.safe_load_all(sys.stdin) if d]
for d in docs:
    if d.get("kind") == "Deployment" and d["metadata"]["name"] in ("web", "emoji", "webapp", "books"):
        a = d["spec"]["template"]["metadata"].setdefault("annotations", {})
        a["config.linkerd.io/proxy-image"] = sys.argv[1]
        a["config.linkerd.io/proxy-version"] = sys.argv[2]
        a["config.linkerd.io/image-pull-policy"] = "IfNotPresent"
print(yaml.safe_dump_all(docs))' "$VEIL_IMAGE" "$VEIL_VERSION" ;;
    esac 2>/dev/null | kubectl -n "$ns" apply -f - >/dev/null
    kubectl -n "$ns" rollout status deploy --timeout=300s >/dev/null || bad "$app deploy"
  done
  sleep 70
  ns="$NS-emojivoto"
  out="$(linkerd viz stat deploy -n "$ns" 2>&1)"
  if echo "$out" | awk '$1 ~ /^(emoji|voting|web)$/ && $3 ~ /%/' | wc -l | grep -q 3; then ok "viz stat (emojivoto: emoji, voting, web have success rates)"; else bad "viz stat emojivoto: $out"; fi
  # viz の Prometheus のスクレイプが回るまで待つ
  edges_ok() { local o; o="$(linkerd viz edges deploy -n "$1" 2>&1)"; shift; for e in "$@"; do echo "$o" | grep -qE "^${e% *} +${e#* } .*√" || return 1; done; }
  retry 120 edges_ok "$ns" "vote-bot web" "web emoji" "web voting"
  out="$(linkerd viz edges deploy -n "$ns" 2>&1)"
  if echo "$out" | grep -qE "^vote-bot +web .*√" && echo "$out" | grep -qE "^web +emoji .*√" && echo "$out" | grep -qE "^web +voting .*√"; then
    ok "viz edges (vote-bot->web, web->emoji, web->voting secured)"; else bad "viz edges: $out"; fi
  out="$(timeout 15 linkerd viz tap deploy/web -n "$ns" --max-rps 5 2>&1 | head -30)"
  if echo "$out" | grep -q "^req id=" && echo "$out" | grep -q "^end id="; then ok "viz tap deploy/web"; else bad "viz tap: $(echo "$out" | head -3)"; fi
  script -qc "stty cols 200 rows 40; TERM=xterm timeout 12 linkerd viz top deploy/web -n $ns" /dev/null > "$TMPDIR/top-$MODE.out" 2>&1
  if sed 's/\x1b\[[0-9;]*[A-Za-z]//g' "$TMPDIR/top-$MODE.out" | grep -aq "EmojiService"; then ok "viz top deploy/web"; else bad "viz top"; fi
  ns="$NS-booksapp"
  out="$(linkerd viz stat deploy -n "$ns" 2>&1)"
  if echo "$out" | awk '$1 ~ /^(authors|books|webapp)$/ && $3 ~ /%/' | wc -l | grep -q 3; then ok "viz stat (booksapp: authors, books, webapp)"; else bad "viz stat booksapp: $out"; fi
  retry 120 edges_ok "$ns" "webapp books" "webapp authors"
  out="$(linkerd viz edges deploy -n "$ns" 2>&1)"
  if echo "$out" | grep -qE "^webapp +books .*√" && echo "$out" | grep -qE "^webapp +authors .*√"; then ok "viz edges (booksapp)"; else bad "viz edges booksapp: $out"; fi
  out="$(linkerd check --proxy -n "$NS-emojivoto" 2>&1)" || true
  if echo "$out" | grep -q "^×"; then bad "linkerd check --proxy (emojivoto): $(echo "$out" | grep -A2 '^×' | head -6)"; else ok "linkerd check --proxy (emojivoto)"; fi
  if [ "$KEEP" != "--keep" ]; then kubectl delete ns "$NS-emojivoto" "$NS-booksapp" --wait=false >/dev/null 2>&1; fi
}

# injected_pods <deploy>: 終わりかけでない（deletionTimestamp の無い）Pod の名前を出す。その Pod が 1 つ以上あり、全部に
# linkerd-proxy が注入されていれば 0。再起動の後に残る終わりかけの古い Pod の注入は数えない（B-712）
injected_pods() {
  kubectl -n "$NS" get pod -l app="$1" -o jsonpath='{range .items[*]}{.metadata.name}{" del="}{.metadata.deletionTimestamp}{" c="}{.spec.initContainers[*].name}{" "}{.spec.containers[*].name}{"\n"}{end}' 2>/dev/null \
    | awk '$2 == "del=" { n++; if ($0 ~ /linkerd-proxy/) print $1; else miss++ } END { exit !(n > 0 && miss == 0) }'
}

# 後から原因を分けるための材料（Pod の行・proxy-injector の最近のイベントとログ）
certs_diag() {
  kubectl -n "$NS" get pod -l app="$1" -o wide 2>&1 | sed 's/^/      /'
  kubectl -n linkerd get events --sort-by=.lastTimestamp 2>&1 | grep -i injector | tail -10 | sed 's/^/      /'
  kubectl -n linkerd logs deploy/linkerd-proxy-injector --tail=20 2>&1 | sed 's/^/      /'
}

# ensure_injected <deploy>: 注入された Pod だけになるまで作り直す（3 回まで）。webhook は失敗を無視するので、
# proxy-injector の準備の前に作った Pod は注入されない
ensure_injected() {
  local i
  for i in 1 2 3; do
    injected_pods "$1" >/dev/null && return 0
    kubectl -n "$NS" rollout restart deploy/"$1" >/dev/null
    kubectl -n "$NS" rollout status deploy/"$1" --timeout=300s >/dev/null
  done
  injected_pods "$1" >/dev/null && return 0
  bad "certs: $1 pods are not injected after 3 restarts"
  certs_diag "$1"
  return 1
}

# cert_exp <pod>: その Pod のプロキシの証明書の期限（UNIX 秒。読めなければ空。30 秒まで待つ）
cert_exp() {
  local e _
  for _ in $(seq 15); do
    e="$(linkerd diagnostics proxy-metrics -n "$NS" "po/$1" 2>/dev/null | awk '/^control_identity_cert_expiration_timestamp_seconds/{print $2; exit}')"
    [ -n "$e" ] && break
    sleep 2
  done
  echo "$e"
}

# 証明書の更新（ワークロードの証明書の有効期間を 1 分にして、更新の後も通信が続く）
certs() {
  log "certs ($MODE)"
  local e1 e2 pod
  linkerd upgrade --set identity.issuer.issuanceLifetime=1m0s 2>/dev/null | kubectl apply -f - >/dev/null 2>&1
  # upgrade は proxy-injector も作り直す。準備ができる前に Pod を作ると注入されない（webhook は失敗を無視する）
  kubectl -n linkerd rollout status deploy/linkerd-identity deploy/linkerd-proxy-injector deploy/linkerd-destination --timeout=300s >/dev/null
  kubectl -n "$NS" rollout restart deploy/whoami deploy/client >/dev/null
  kubectl -n "$NS" rollout status deploy/whoami deploy/client --timeout=300s >/dev/null
  if ensure_injected whoami && ensure_injected client; then
    # 期限は名前で決めた同じ Pod から 2 回読む（deploy/whoami は終わりかけの古い Pod を選び得る。B-712）
    pod="$(injected_pods whoami | head -1)"
    e1="$(cert_exp "$pod")"
    # 最初の期限が 1 時間より先なら、寿命の設定が効く前に発行した証明書（24 時間）なので、もう 1 回作り直す
    if [ -n "$e1" ] && awk -v a="$e1" -v now="$(date +%s)" 'BEGIN{exit !(a > now + 3600)}'; then
      kubectl -n "$NS" rollout restart deploy/whoami >/dev/null
      kubectl -n "$NS" rollout status deploy/whoami --timeout=300s >/dev/null
      if ensure_injected whoami; then pod="$(injected_pods whoami | head -1)"; e1="$(cert_exp "$pod")"; else e1=""; fi
    fi
    sleep 75
    e2=""
    [ -n "$e1" ] && e2="$(cert_exp "$pod")"
    # 期限が変わり、まだ切れていないこと（更新後の方が早く切れることがある）
    if [ -n "$e1" ] && [ -n "$e2" ] && awk -v a="$e1" -v b="$e2" -v now="$(date +%s)" 'BEGIN{exit !(b != a && b > now)}'; then
      ok "workload certificate renewed ($pod: $e1 -> $e2)"
    else
      bad "certificate not renewed ($pod): $e1 -> $e2"
      certs_diag whoami
    fi
    if retry 30 sh -c "kubectl -n $NS exec deploy/client -c curl -- curl -s -m 5 http://whoami/ | grep -q '^L5d-Client-Id: client'"; then ok "mTLS keeps working after the renewal"; else bad "mTLS after renewal"; fi
  fi
  linkerd upgrade --set identity.issuer.issuanceLifetime=24h0m0s 2>/dev/null | kubectl apply -f - >/dev/null 2>&1
  kubectl -n linkerd rollout status deploy/linkerd-identity deploy/linkerd-proxy-injector deploy/linkerd-destination --timeout=300s >/dev/null
}

# ---------------------------------------------------------------------------
# egress: EgressNetwork の Deny と、HTTPRoute・TLSRoute の hostnames（B-1021・B-1145）
# ---------------------------------------------------------------------------

# クラスタの外の宛先は、kind のノードを足した docker の内部ネットワーク（TEST-NET-2。インターネットへは出ない）に置く。
# kind の既定のネットワーク（172.18.0.0/16 など）は Linkerd の clusterNetworks の内なので、EgressNetwork が Accepted に
# ならず（EgressReasonNetworkOverlap）、ルートが付かない
EG_DNET=zz-veil-egress
EG_HTTP_IP=198.51.100.10
EG_FORTIO_IP=198.51.100.11
EG_TLS_IP=198.51.100.12

egress_down() {
  local n
  docker rm -f veil-eg-http veil-eg-fortio veil-eg-tls >/dev/null 2>&1
  for n in $(kind get nodes --name "$CLUSTER" 2>/dev/null); do
    docker network disconnect "$EG_DNET" "$n" >/dev/null 2>&1
  done
  docker network rm "$EG_DNET" >/dev/null 2>&1
}

# 宛先: HTTP（http-echo。要求を 1 行ずつ記録する）・gRPC と TCP の echo（fortio）・TLS（whoami。どの SNI でも受ける）
egress_up() {
  local n certs="$TMPDIR/egress-tls"
  egress_down
  docker network create --internal --subnet 198.51.100.0/24 "$EG_DNET" >/dev/null || return 1
  for n in $(kind get nodes --name "$CLUSTER"); do
    docker network connect "$EG_DNET" "$n" || return 1
  done
  mkdir -p "$certs"
  openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj /CN=allowed.egress.test \
    -keyout "$certs/tls.key" -out "$certs/tls.crt" >/dev/null 2>&1 || return 1
  chmod 0644 "$certs/tls.key" "$certs/tls.crt"
  docker run -d --name veil-eg-http --network "$EG_DNET" --ip "$EG_HTTP_IP" \
    hashicorp/http-echo:latest -listen=:5678 -text=egress >/dev/null || return 1
  docker run -d --name veil-eg-fortio --network "$EG_DNET" --ip "$EG_FORTIO_IP" \
    fortio/fortio:latest server -http-port 8080 -grpc-port 8079 -tcp-port 8078 -redirect-port disabled >/dev/null || return 1
  docker run -d --name veil-eg-tls --network "$EG_DNET" --ip "$EG_TLS_IP" -v "$certs:/certs:ro" \
    traefik/whoami:latest -port 8443 -cert /certs/tls.crt -key /certs/tls.key -verbose >/dev/null || return 1
}

# TLSRoute は Gateway API の experimental の CRD。policy controller は起動の時にだけ TLSRoute の API の有無を調べるので、
# 足した時は destination を起動し直す
egress_tlsroute_crd() {
  kubectl get crd tlsroutes.gateway.networking.k8s.io >/dev/null 2>&1 && return 0
  kubectl apply -f https://raw.githubusercontent.com/kubernetes-sigs/gateway-api/v1.2.1/config/crd/experimental/gateway.networking.k8s.io_tlsroutes.yaml >/dev/null || return 1
  kubectl wait --for=condition=Established --timeout=120s crd/tlsroutes.gateway.networking.k8s.io >/dev/null || return 1
  kubectl -n linkerd rollout restart deploy/linkerd-destination >/dev/null
  kubectl -n linkerd rollout status deploy/linkerd-destination --timeout=300s >/dev/null
}

# eg_code <curl args...>: client からの要求の HTTP の状態（応答が無ければ 000）
eg_code() { cexec curl -s -m 5 -o /dev/null -w '%{http_code}' "$@" 2>/dev/null; true; }
eg_is() { [ "$(eg_code "${@:2}")" = "$1" ]; } # eg_is <want> <curl args...>
# eg_reached <container> <path>: 宛先の記録にその要求が在る（pipefail の下なので grep -q は使わない）
eg_reached() { docker logs "$1" 2>&1 | grep -F -- "$2" >/dev/null; }
# eg_not_reached <container> <path> <label>
eg_not_reached() {
  sleep 2 # 宛先は応答の後に記録する
  if eg_reached "$1" "$2"; then
    bad "$3: a request reached the external server"
    docker logs "$1" 2>&1 | grep -F -- "$2" | head -5 | sed 's/^/      /'
  else
    ok "$3: nothing reached the external server"
  fi
}

# eg_grpc <cexec|pexec>: 外の fortio への gRPC の要求の grpc-status（応答に無ければ空）
eg_grpc() {
  "$1" sh -c "printf '\\000\\000\\000\\000\\000' > /tmp/grpc-req; curl -s -m 10 --http2-prior-knowledge -H 'content-type: application/grpc' -H 'te: trailers' --data-binary @/tmp/grpc-req -D - -o /dev/null http://$EG_FORTIO_IP:8079/grpc.health.v1.Health/Check" 2>/dev/null \
    | tr -d '\r' | awk -F': *' 'tolower($1) == "grpc-status" { print $2 }' | tail -1
}

# eg_tcp <cexec|pexec> <token>: 外の TCP の echo へ、HTTP でも TLS でもないバイトを送る。返った物と、curl の終了コードを出す。
# rc=0・55・56 は相手が閉じた。rc=28 は期限（15 秒 = プロトコルの検出の期限 10 秒より長い）まで開いたまま。
# 標準入力は送ったらすぐ閉じる: curl は -m があると標準入力を待つ間は相手の切断を見ない。busybox の nc は、相手が閉じても
# 標準入力が終わるまで残る
eg_tcp() {
  "$1" sh -c "printf '\\001\\002$2\\n' | { curl -s -m 15 telnet://$EG_FORTIO_IP:8078; echo \" rc=\$?\"; }" 2>/dev/null
}

# 外の宛先が、mesh の外の Pod から直接は届く（拒否の確かめが、宛先や経路の不調で緑にならないように）
egress_direct() {
  [ "$(pexec curl -s -m 5 -o /dev/null -w '%{http_code}' "http://$EG_HTTP_IP:5678/direct" 2>/dev/null)" = 200 ] \
    && eg_reached veil-eg-http /direct \
    && [ "$(eg_grpc pexec)" = 0 ] \
    && eg_tcp pexec eg-direct | grep -a eg-direct >/dev/null \
    && [ "$(pexec curl -sk -m 5 -o /dev/null -w '%{http_code}' --resolve "blocked.egress.test:8443:$EG_TLS_IP" https://blocked.egress.test:8443/direct 2>/dev/null)" = 200 ]
}

# a・c・d: ルートの無い Deny の EgressNetwork（HTTP・gRPC・TCP）
egress_deny() {
  local c1 c2 out want
  cat <<EOF | kubectl -n "$NS" apply -f - >/dev/null
apiVersion: policy.linkerd.io/v1alpha1
kind: EgressNetwork
metadata: {name: eg-http}
spec:
  trafficPolicy: Deny
  networks: [{cidr: $EG_HTTP_IP/32}, {cidr: $EG_FORTIO_IP/32}]
EOF
  retry 60 eg_is 403 "http://$EG_HTTP_IP:5678/a-warm" || true
  c1="$(eg_code "http://$EG_HTTP_IP:5678/a-deny-get")"
  c2="$(eg_code -X POST -d x "http://$EG_HTTP_IP:5678/a-deny-post")"
  if [ "$c1 $c2" = "403 403" ]; then ok "EgressNetwork Deny: HTTP GET and POST -> 403"; else bad "EgressNetwork Deny HTTP: GET $c1, POST $c2 (want 403)"; fi
  eg_not_reached veil-eg-http /a-deny "EgressNetwork Deny (HTTP)"
  # 本家は、HTTP のルートの失敗を gRPC の要求には status に依らず FAILED_PRECONDITION (9) で返し、veil は 403 を PERMISSION_DENIED (7) にする
  if is_veil client; then want=7; else want=9; fi
  out="$(eg_grpc cexec)"
  if [ "$out" = "$want" ]; then ok "EgressNetwork Deny: gRPC -> grpc-status $want"; else bad "EgressNetwork Deny gRPC: grpc-status '$out' (want $want)"; fi
  # 対照: 直接の接続は echo が返り、開いたまま（下の「閉じた」の測り方が、開いた接続を閉じたと読まない事）
  out="$(eg_tcp pexec eg-tcp-open | tr -d '\0\001\002')"
  if echo "$out" | grep -a eg-tcp-open >/dev/null && echo "$out" | grep -a 'rc=28$' >/dev/null; then
    ok "TCP without the mesh: the data is echoed and the connection stays open"
  else
    bad "TCP without the mesh: want the echo and rc=28: $out"
  fi
  out="$(eg_tcp cexec eg-tcp-deny | tr -d '\0\001\002')"
  if echo "$out" | grep -a eg-tcp-deny >/dev/null; then
    bad "EgressNetwork Deny TCP: the external server echoed the data: $out"
  elif echo "$out" | grep -aE 'rc=(0|55|56)$' >/dev/null; then
    ok "EgressNetwork Deny: TCP connection is closed and nothing is echoed"
  else
    bad "EgressNetwork Deny TCP: the connection was not closed: $out"
  fi
}

# b: 同じ EgressNetwork に、hostnames の在る HTTPRoute。制御プレーンは、ルートの後ろに hostnames の無い拒否の既定の
# ルートを足すので、ほかのホストは 404 でなく 403。parentRef の port は必須
egress_hostnames() {
  local out c
  cat <<EOF | kubectl -n "$NS" apply -f - >/dev/null
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: eg-allow-host}
spec:
  parentRefs: [{name: eg-http, kind: EgressNetwork, group: policy.linkerd.io, port: 5678}]
  hostnames: [allowed.egress.test]
  rules:
  - backendRefs: [{name: eg-http, kind: EgressNetwork, group: policy.linkerd.io, port: 5678}]
EOF
  retry 60 eg_is 200 -H 'Host: allowed.egress.test' "http://$EG_HTTP_IP:5678/b-warm" || true
  out="$(cexec curl -s -m 5 -H 'Host: allowed.egress.test' "http://$EG_HTTP_IP:5678/b-allowed" 2>/dev/null)" || true
  if [ "$out" = egress ] && retry 10 eg_reached veil-eg-http /b-allowed; then
    ok "HTTPRoute hostnames: the allowed host reaches the external server"
  else
    bad "HTTPRoute hostnames: allowed host: '$out'"
    kubectl -n "$NS" get httproutes.gateway.networking.k8s.io eg-allow-host -o jsonpath='{.status}' 2>&1 | sed 's/^/      /'
    echo
  fi
  c="$(eg_code -H 'Host: blocked.egress.test' "http://$EG_HTTP_IP:5678/b-other")"
  if [ "$c" = 403 ]; then ok "HTTPRoute hostnames: another host -> 403"; else bad "HTTPRoute hostnames: another host: $c (want 403)"; fi
  eg_not_reached veil-eg-http /b-other "HTTPRoute hostnames (another host)"
  c="$(eg_code "http://$EG_HTTP_IP:5678/b-address")"
  if [ "$c" = 403 ]; then ok "HTTPRoute hostnames: the address as the host -> 403"; else bad "HTTPRoute hostnames: address as host: $c (want 403)"; fi
  eg_not_reached veil-eg-http /b-address "HTTPRoute hostnames (address as host)"
}

# e: TLSRoute の hostnames（SNI）。ほかの SNI・SNI の無い TLS・平文は閉じる。HTTPRoute の在る EgressNetwork では
# 制御プレーンが TLSRoute を使わないので、別の EgressNetwork にする
egress_tls() {
  local c
  cat <<EOF | kubectl -n "$NS" apply -f - >/dev/null
apiVersion: policy.linkerd.io/v1alpha1
kind: EgressNetwork
metadata: {name: eg-tls}
spec:
  trafficPolicy: Deny
  networks: [{cidr: $EG_TLS_IP/32}]
---
apiVersion: gateway.networking.k8s.io/v1alpha2
kind: TLSRoute
metadata: {name: eg-allow-sni}
spec:
  parentRefs: [{name: eg-tls, kind: EgressNetwork, group: policy.linkerd.io, port: 8443}]
  hostnames: [allowed.egress.test]
  rules:
  - backendRefs: [{name: eg-tls, kind: EgressNetwork, group: policy.linkerd.io, port: 8443}]
EOF
  retry 60 eg_is 200 -k --resolve "allowed.egress.test:8443:$EG_TLS_IP" https://allowed.egress.test:8443/e-warm || true
  c="$(eg_code -k --resolve "allowed.egress.test:8443:$EG_TLS_IP" https://allowed.egress.test:8443/e-allowed)"
  if [ "$c" = 200 ]; then
    ok "TLSRoute hostnames: the allowed SNI is relayed"
  else
    bad "TLSRoute hostnames: allowed SNI: $c (want 200)"
    kubectl -n "$NS" get tlsroutes.gateway.networking.k8s.io eg-allow-sni -o jsonpath='{.status}' 2>&1 | sed 's/^/      /'
    echo
  fi
  c="$(eg_code -k --resolve "blocked.egress.test:8443:$EG_TLS_IP" https://blocked.egress.test:8443/e-other)"
  if [ "$c" = 000 ]; then ok "TLSRoute hostnames: another SNI is closed"; else bad "TLSRoute hostnames: another SNI: $c (want a closed connection)"; fi
  c="$(eg_code -k "https://$EG_TLS_IP:8443/e-nosni")"
  if [ "$c" = 000 ]; then ok "TLSRoute hostnames: TLS without SNI is closed"; else bad "TLSRoute hostnames: TLS without SNI: $c (want a closed connection)"; fi
  # 宛先へ届けば、TLS の受け口は 400 を返す
  c="$(eg_code "http://$EG_TLS_IP:8443/e-plain")"
  if [ "$c" = 000 ]; then ok "TLSRoute hostnames: plaintext is closed"; else bad "TLSRoute hostnames: plaintext: $c (want a closed connection)"; fi
  eg_not_reached veil-eg-tls /e-other "TLSRoute hostnames (another SNI)"
  eg_not_reached veil-eg-tls /e-nosni "TLSRoute hostnames (no SNI)"
}

# f: inbound の hostnames。Server に付けた hostnames の在る HTTPRoute の認可は、そのホストの要求にだけ効く
egress_inbound_hosts() {
  local c="" c2="" o="" o2=""
  # <client か client2 の exec> <host>
  in_code() { "$1" curl -s -m 5 -o /dev/null -w '%{http_code}' -H "Host: $2" http://whoami/ 2>/dev/null; true; }
  in_codes() {
    c="$(in_code cexec api.egress.test)"; c2="$(in_code c2exec api.egress.test)"
    o="$(in_code cexec other.egress.test)"; o2="$(in_code c2exec other.egress.test)"
  }
  cat <<EOF | kubectl -n "$NS" apply -f - >/dev/null
apiVersion: policy.linkerd.io/v1beta3
kind: Server
metadata: {name: eg-whoami}
spec:
  podSelector: {matchLabels: {app: whoami}}
  port: 80
  proxyProtocol: HTTP/1
---
apiVersion: policy.linkerd.io/v1beta3
kind: HTTPRoute
metadata: {name: eg-host}
spec:
  parentRefs: [{name: eg-whoami, kind: Server, group: policy.linkerd.io}]
  hostnames: [api.egress.test]
  rules:
  - matches: [{path: {type: PathPrefix, value: /}}]
---
apiVersion: policy.linkerd.io/v1alpha1
kind: MeshTLSAuthentication
metadata: {name: eg-client2}
spec:
  identities: ["client2.$NS.serviceaccount.identity.linkerd.cluster.local"]
---
apiVersion: policy.linkerd.io/v1alpha1
kind: AuthorizationPolicy
metadata: {name: eg-host-client2}
spec:
  targetRef: {group: policy.linkerd.io, kind: HTTPRoute, name: eg-host}
  requiredAuthenticationRefs: [{name: eg-client2, kind: MeshTLSAuthentication, group: policy.linkerd.io}]
EOF
  in_host_only() { in_codes; [ "$c $c2 $o $o2" = "403 200 404 404" ]; }
  retry 60 in_host_only || true
  if [ "$c" = 403 ] && [ "$c2" = 200 ]; then
    ok "inbound hostnames: the route's authorization applies to its host (client 403, client2 200)"
  else
    bad "inbound hostnames: host of the route: client $c (want 403), client2 $c2 (want 200)"
  fi
  # 当たるルートが無い要求は 404（ルートの認可で許可も拒否もされない）
  if [ "$o $o2" = "404 404" ]; then
    ok "inbound hostnames: another host matches no route (404 for client and client2)"
  else
    bad "inbound hostnames: another host: client $o, client2 $o2 (want 404 404)"
  fi
  # hostnames の無いルート（client だけ許可）を足す。ホストごとの認可が混ざらない
  cat <<EOF | kubectl -n "$NS" apply -f - >/dev/null
apiVersion: policy.linkerd.io/v1beta3
kind: HTTPRoute
metadata: {name: eg-any-host}
spec:
  parentRefs: [{name: eg-whoami, kind: Server, group: policy.linkerd.io}]
  rules:
  - matches: [{path: {type: PathPrefix, value: /}}]
---
apiVersion: policy.linkerd.io/v1alpha1
kind: MeshTLSAuthentication
metadata: {name: eg-client}
spec:
  identities: ["client.$NS.serviceaccount.identity.linkerd.cluster.local"]
---
apiVersion: policy.linkerd.io/v1alpha1
kind: AuthorizationPolicy
metadata: {name: eg-any-client}
spec:
  targetRef: {group: policy.linkerd.io, kind: HTTPRoute, name: eg-any-host}
  requiredAuthenticationRefs: [{name: eg-client, kind: MeshTLSAuthentication, group: policy.linkerd.io}]
EOF
  in_both() { in_codes; [ "$c $c2 $o $o2" = "403 200 200 403" ]; }
  retry 60 in_both || true
  if [ "$c $c2 $o $o2" = "403 200 200 403" ]; then
    ok "inbound hostnames: each host gets only its own route's authorization"
  else
    bad "inbound hostnames with two routes: host of the route: client $c client2 $c2 (want 403 200); another host: client $o client2 $o2 (want 200 403)"
  fi
  kubectl -n "$NS" delete authorizationpolicy.policy.linkerd.io eg-host-client2 eg-any-client >/dev/null 2>&1
  kubectl -n "$NS" delete httproute.policy.linkerd.io eg-host eg-any-host >/dev/null 2>&1
  kubectl -n "$NS" delete meshtlsauthentication eg-client eg-client2 >/dev/null 2>&1
  kubectl -n "$NS" delete servers.policy.linkerd.io eg-whoami >/dev/null 2>&1
}

egress() {
  log "egress ($MODE)"
  local tls=1 c
  egress_tlsroute_crd || { bad "egress: TLSRoute CRD"; tls=0; }
  if egress_up && retry 60 egress_direct; then
    egress_deny
    egress_hostnames
    [ "$tls" = 1 ] && egress_tls
  else
    bad "egress: the external servers are not reachable from a pod outside the mesh"
  fi
  egress_inbound_hosts
  if [ $FAIL != 0 ]; then
    for c in veil-eg-http veil-eg-fortio veil-eg-tls; do
      echo "  --- $c"
      docker logs --tail=20 "$c" 2>&1 | sed 's/^/      /'
    done
    kubectl -n "$NS" get egressnetworks.policy.linkerd.io -o jsonpath='{range .items[*]}{.metadata.name}{" "}{.status}{"\n"}{end}' 2>&1 | sed 's/^/      /'
  fi
  kubectl -n "$NS" delete httproutes.gateway.networking.k8s.io eg-allow-host >/dev/null 2>&1
  [ "$tls" = 1 ] && kubectl -n "$NS" delete tlsroutes.gateway.networking.k8s.io eg-allow-sni >/dev/null 2>&1
  kubectl -n "$NS" delete egressnetworks.policy.linkerd.io eg-http eg-tls >/dev/null 2>&1
  [ "$KEEP" != "--keep" ] && egress_down
}

# ---------------------------------------------------------------------------
# fixtures: policy と destination の制御プレーンの応答の控え（VEIL_MESH_LINKERD_RECORD）。identity の応答と秘密鍵は
# 保存も取り出しもせず、渡す前に mesh-fixtures-lib.sh の fx_publish が検査する
# ---------------------------------------------------------------------------

# fixtures_image: 保存の環境変数を持つイメージを作り、veil の Pod をそれにする（注入には環境変数を足す注釈が無い）
fixtures_image() {
  [ "$MODE" = veil ] || { echo "fixtures runs only in the veil mode"; exit 2; }
  printf 'FROM %s\nENV VEIL_MESH_LINKERD_RECORD=%s\n' "$VEIL_IMAGE:$VEIL_VERSION" "$RECORD_DIR" \
    | docker build -q -t "$VEIL_IMAGE-record:$VEIL_VERSION" - >/dev/null || { echo "failed to build the record image"; exit 1; }
  VEIL_IMAGE="$VEIL_IMAGE-record"
}

# fixtures_copy <app> <置き場>: その Pod の veil が保存した応答を kind のノードの側から写し、警告の種類を添える
fixtures_copy() {
  local pod uid node d f dir="$2/$1" policy=""
  pod="$(kubectl -n "$NS" get pod -l app="$1" -o name | head -1)"
  uid="$(kubectl -n "$NS" get "$pod" -o jsonpath='{.metadata.uid}')"
  node="$(kubectl -n "$NS" get "$pod" -o jsonpath='{.spec.nodeName}')"
  [ -n "$uid" ] && [ -n "$node" ] || { bad "fixtures: no pod for $1"; return; }
  d="$(docker exec "$node" find "/var/lib/kubelet/pods/$uid/volumes/kubernetes.io~empty-dir" -type d -name "${RECORD_DIR##*/}")"
  [ -n "$d" ] || { bad "fixtures: $1 recorded nothing"; return; }
  mkdir -p "$dir"
  for f in $(docker exec "$node" ls "$d"); do
    case "$f" in
      [0-9]*.pb) docker exec "$node" cat "$d/$f" > "$dir/$f" || bad "fixtures: $1: cannot copy $f" ;;
    esac
  done
  kubectl -n "$NS" logs "$pod" -c linkerd-proxy 2>/dev/null | fx_warnings > "$dir/warnings.txt" || true
  for f in "$dir"/*Policies*.pb; do [ -f "$f" ] && policy=1; done
  if [ -n "$policy" ]; then ok "fixtures: $1: $(find "$dir" -name '*.pb' | wc -l) responses"; else bad "fixtures: $1: no policy response was recorded"; fi
}

# fixtures_expect <置き場> <バイト列に在るはずの文字列> <何が>
fixtures_expect() {
  if grep -rqaF --include='*.pb' -- "$2" "$1"; then ok "fixtures: $3"; else bad "fixtures: $3 is not in the recorded responses"; fi
}

fixtures() {
  log "fixtures ($MODE)"
  # shellcheck source=tools/k8s/mesh-fixtures-lib.sh
  . "$ROOT/tools/k8s/mesh-fixtures-lib.sh"
  local stage="$TMPDIR/linkerd-fixtures" app
  rm -rf "$stage"
  egress_tlsroute_crd || bad "fixtures: TLSRoute CRD"
  # inbound: Server・認証・認可・ルート・レート制限
  kubectl -n "$NS" apply -f - >/dev/null <<EOF || bad "fixtures: apply inbound policies"
apiVersion: policy.linkerd.io/v1beta3
kind: Server
metadata: {name: whoami-http}
spec:
  podSelector: {matchLabels: {app: whoami}}
  port: 80
  proxyProtocol: HTTP/1
---
apiVersion: policy.linkerd.io/v1beta3
kind: Server
metadata: {name: fortio-grpc}
spec:
  podSelector: {matchLabels: {app: fortio}}
  port: 8079
  proxyProtocol: gRPC
---
apiVersion: policy.linkerd.io/v1beta3
kind: Server
metadata: {name: fortio-tcp}
spec:
  podSelector: {matchLabels: {app: fortio}}
  port: 8078
  proxyProtocol: opaque
---
apiVersion: policy.linkerd.io/v1alpha1
kind: MeshTLSAuthentication
metadata: {name: clients}
spec:
  identities: ["client.$NS.serviceaccount.identity.linkerd.cluster.local", "client2.$NS.serviceaccount.identity.linkerd.cluster.local"]
---
apiVersion: policy.linkerd.io/v1alpha1
kind: NetworkAuthentication
metadata: {name: pods}
spec:
  networks: [{cidr: 10.0.0.0/8, except: [10.255.0.0/16]}, {cidr: 192.0.2.0/24}]
---
apiVersion: policy.linkerd.io/v1alpha1
kind: AuthorizationPolicy
metadata: {name: whoami-clients}
spec:
  targetRef: {group: policy.linkerd.io, kind: Server, name: whoami-http}
  requiredAuthenticationRefs: [{name: clients, kind: MeshTLSAuthentication, group: policy.linkerd.io}]
---
apiVersion: policy.linkerd.io/v1alpha1
kind: AuthorizationPolicy
metadata: {name: fortio-grpc-clients}
spec:
  targetRef: {group: policy.linkerd.io, kind: Server, name: fortio-grpc}
  requiredAuthenticationRefs: [{name: clients, kind: MeshTLSAuthentication, group: policy.linkerd.io}]
---
apiVersion: policy.linkerd.io/v1beta3
kind: HTTPRoute
metadata: {name: whoami-in}
spec:
  parentRefs: [{name: whoami-http, kind: Server, group: policy.linkerd.io}]
  hostnames: [whoami, "*.example.test"]
  rules:
  - matches: [{path: {type: PathPrefix, value: /app}, method: GET, headers: [{name: x-t9, value: "1"}], queryParams: [{name: q, value: "1"}]}]
    filters:
    - type: RequestHeaderModifier
      requestHeaderModifier: {set: [{name: x-inbound, value: "1"}], remove: [x-debug]}
  - matches: [{path: {type: PathPrefix, value: /}}]
---
apiVersion: policy.linkerd.io/v1alpha1
kind: AuthorizationPolicy
metadata: {name: whoami-in-network}
spec:
  targetRef: {group: policy.linkerd.io, kind: HTTPRoute, name: whoami-in}
  requiredAuthenticationRefs: [{name: pods, kind: NetworkAuthentication, group: policy.linkerd.io}]
EOF
  # レート制限（制御プレーンの版が対応していなければ FAIL で分かる）
  kubectl -n "$NS" apply -f - >/dev/null <<EOF || bad "fixtures: apply HTTPLocalRateLimitPolicy"
apiVersion: policy.linkerd.io/v1alpha1
kind: HTTPLocalRateLimitPolicy
metadata: {name: whoami-ratelimit}
spec:
  targetRef: {group: policy.linkerd.io, kind: Server, name: whoami-http}
  total: {requestsPerSecond: 1000}
  identity: {requestsPerSecond: 500}
  overrides:
  - requestsPerSecond: 100
    clientRefs: [{kind: ServiceAccount, name: client2}]
EOF
  # outbound: ヘッダの書き換え（規則と backendRef）・リダイレクト・重み・期限と再試行の注釈・gRPC・失敗の蓄積
  kubectl -n "$NS" apply -f - >/dev/null <<EOF || bad "fixtures: apply outbound routes"
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata:
  name: whoami-out
  annotations: {retry.linkerd.io/http: "5xx", retry.linkerd.io/limit: "2", retry.linkerd.io/timeout: 500ms}
spec:
  parentRefs: [{name: whoami, kind: Service, group: "", port: 80}]
  rules:
  - matches: [{path: {type: PathPrefix, value: /old}}]
    filters:
    - type: RequestRedirect
      requestRedirect: {scheme: http, hostname: whoami-b, path: {type: ReplaceFullPath, replaceFullPath: /new}, statusCode: 301}
  - matches: [{path: {type: PathPrefix, value: /}}]
    timeouts: {request: 5s, backendRequest: 2s}
    filters:
    - type: RequestHeaderModifier
      requestHeaderModifier: {set: [{name: x-veil-t9-rule, value: "1"}], add: [{name: x-hop, value: a}], remove: [x-debug]}
    backendRefs:
    - name: whoami
      port: 80
      weight: 80
      filters:
      - type: RequestHeaderModifier
        requestHeaderModifier: {set: [{name: x-veil-t9-backend, value: v1}]}
    - {name: whoami-b, port: 80, weight: 20}
---
apiVersion: gateway.networking.k8s.io/v1
kind: GRPCRoute
metadata:
  name: fortio-grpc-out
  annotations: {retry.linkerd.io/grpc: unavailable, retry.linkerd.io/limit: "2", timeout.linkerd.io/request: 5s}
spec:
  parentRefs: [{name: fortio, kind: Service, group: "", port: 8079}]
  rules:
  - matches: [{method: {service: fgrpc.PingServer, method: Ping}}]
    backendRefs: [{name: fortio, port: 8079}]
EOF
  kubectl -n "$NS" annotate --overwrite svc/fortio timeout.linkerd.io/request=10s timeout.linkerd.io/idle=1m retry.linkerd.io/http=gateway-error >/dev/null || bad "fixtures: annotate fortio"
  kubectl -n "$NS" annotate --overwrite svc/whoami-b balancer.linkerd.io/failure-accrual=consecutive \
    balancer.linkerd.io/failure-accrual-consecutive-max-failures=3 balancer.linkerd.io/failure-accrual-consecutive-min-penalty=10s >/dev/null \
    || bad "fixtures: annotate whoami-b"
  # EgressNetwork（egress の組と同じ形。宛先は在らなくても、ポリシーは届く）
  kubectl -n "$NS" apply -f - >/dev/null <<EOF || bad "fixtures: apply EgressNetwork"
apiVersion: policy.linkerd.io/v1alpha1
kind: EgressNetwork
metadata: {name: eg-http}
spec:
  trafficPolicy: Deny
  networks: [{cidr: $EG_HTTP_IP/32}, {cidr: $EG_FORTIO_IP/32}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: eg-allow-host}
spec:
  parentRefs: [{name: eg-http, kind: EgressNetwork, group: policy.linkerd.io, port: 5678}]
  hostnames: [allowed.egress.test]
  rules:
  - backendRefs: [{name: eg-http, kind: EgressNetwork, group: policy.linkerd.io, port: 5678}]
---
apiVersion: policy.linkerd.io/v1alpha1
kind: EgressNetwork
metadata: {name: eg-tls}
spec:
  trafficPolicy: Deny
  networks: [{cidr: $EG_TLS_IP/32}]
---
apiVersion: gateway.networking.k8s.io/v1alpha2
kind: TLSRoute
metadata: {name: eg-allow-sni}
spec:
  parentRefs: [{name: eg-tls, kind: EgressNetwork, group: policy.linkerd.io, port: 8443}]
  hostnames: [allowed.egress.test]
  rules:
  - backendRefs: [{name: eg-tls, kind: EgressNetwork, group: policy.linkerd.io, port: 8443}]
EOF
  sleep 15
  # 応答は、プロキシが宛先・ポートを初めて使った時に購読して届く。成否は問わず、場面の宛先へ 1 度ずつ送る
  local i
  for i in 1 2; do
    cexec curl -s -m 5 -o /dev/null http://whoami/ || true
    cexec curl -s -m 5 -o /dev/null http://whoami/old || true
    cexec curl -s -m 5 -o /dev/null http://whoami-b/ || true
    c2exec curl -s -m 5 -o /dev/null -H 'x-t9: 1' 'http://whoami/app?q=1' || true
    cexec curl -s -m 5 -o /dev/null http://fortio:8080/echo || true
    fexec fortio load -grpc -ping -n 2 -qps 0 -loglevel Error fortio:8079 >/dev/null 2>&1 || true
    fexec fortio load -n 2 -qps 0 -loglevel Error tcp://fortio:8078 >/dev/null 2>&1 || true
    cexec curl -s -m 5 -o /dev/null -H 'Host: allowed.egress.test' "http://$EG_HTTP_IP:5678/t9" || true
    cexec curl -s -m 5 -o /dev/null "http://$EG_FORTIO_IP:8080/t9" || true
    cexec curl -s -k -m 5 -o /dev/null --resolve "allowed.egress.test:8443:$EG_TLS_IP" https://allowed.egress.test:8443/t9 || true
    sleep 10
  done
  for app in client client2 whoami fortio; do fixtures_copy "$app" "$stage"; done
  fixtures_expect "$stage" x-veil-t9-rule "the outbound rule header modifier"
  fixtures_expect "$stage" x-veil-t9-backend "the backendRef header modifier"
  fixtures_expect "$stage" x-inbound "the inbound HTTPRoute"
  fixtures_expect "$stage" allowed.egress.test "the EgressNetwork routes"
  if fx_publish "$stage" "${MESH_FIXTURES_OUT:-$ROOT/tests/fixtures}/linkerd/$VEIL_VERSION"; then ok "fixtures: published"; else bad "fixtures: not published"; fi
}

cleanup() {
  if [ "$KEEP" != "--keep" ]; then
    kubectl delete ns "$NS" "$NS-plain" --wait=false >/dev/null 2>&1
  fi
}

[ "$SUITE" != fixtures ] || fixtures_image
ensure_cluster
deploy || { bad "deploy"; cleanup; exit 1; }
case "$SUITE" in
  smoke) smoke ;;
  tasks) tasks ;;
  ops) ops ;;
  outage) outage ;;
  viz) viz ;;
  certs) certs ;;
  egress) egress ;;
  fixtures) fixtures ;;
  all) smoke; tasks; ops; outage; certs; viz; egress ;;
esac
cleanup
echo "== $MODE/$SUITE: pass=$PASS $([ $FAIL = 0 ] && echo ALL OK || echo FAILED)"
exit $FAIL
