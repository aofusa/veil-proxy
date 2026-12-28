#!/usr/bin/env bash
# istiod が生成した xDS をフィクスチャとして保存する（F-222）。kind の Istio に代表的な設定を場面ごとの名前空間に入れ、
# veil のプロキシが受け取った Delta ADS の応答をそのまま保存する。
#
#   tools/k8s/mesh-fixtures.sh     → tests/fixtures/istio/<Istio の版>/<場面>/NNNN-<型>.pb
#
# 場面（1 ディレクトリ = 1 つのプロキシが受けた応答。場面の名前空間は、次の場面の前に消す = ほかの場面のサービスが入らない）:
#   client・whoami     サイドカー 2 つ（outbound・inbound）と、VirtualService・DestinationRule・ServiceEntry・
#                      PeerAuthentication・AuthorizationPolicy・RequestAuthentication・Telemetry
#   sidecar-client     outbound: VirtualService（重みつき宛先の authority の書き換えほか）・DestinationRule・ServiceEntry・Sidecar
#   sidecar-server     inbound: AuthorizationPolicy（ALLOW・DENY・dry-run・{*} のパス）・RequestAuthentication・
#                      PeerAuthentication（STRICT とポートごとの DISABLE）・Telemetry
#   wasm-server        WasmPlugin（ECDS）
#   gapi-gateway       Gateway API の Gateway（connectionSettings の profile: EDGE）・HTTPRoute・GRPCRoute
#   ingress-gateway    istio の Gateway と VirtualService（corsPolicy・fault・mirror・rewrite・retries）
#   waypoint           ambient の waypoint（HTTPRoute・認可）。WDS の応答も同じストリームで入る
#
# veil は環境変数 VEIL_MESH_XDS_RECORD のディレクトリへ応答を書く（SDS の応答＝秘密鍵は書かない）。渡す前に秘密が無い事を
# mesh-fixtures-lib.sh の fx_publish が検査する。各場面の warnings.txt は、プロキシが「読まない」と警告した欄の種類。
# 保存したものは tests/mesh_istio_fixtures.rs が変換して、全部 ACK できること（NACK の理由が無いこと）と主な中身を確かめる。
# 前提: mesh-e2e.sh と同じ（kind のクラスタ・Istio〈ambient のプロファイル〉・veil のイメージ）。
#
#   MESH_FIXTURES_OUT=<ディレクトリ>  保存先の根（既定 tests/fixtures）
#   MESH_FIXTURES_CLEAN=1             E2E の後の使い捨てのクラスタ向け: mesh-e2e.sh の名前空間と観測の追加の配置を消してから
#                                     取る（サイドカーの控えにはクラスタの全サービスが入る）
set -uo pipefail
export PATH="$HOME/.local/bin:$PATH"
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
mkdir -p "$ROOT/target/tmp"
export TMPDIR="$ROOT/target/tmp"
CLUSTER="${KIND_CLUSTER:-mesh}"
ISTIO_VERSION="${ISTIO_VERSION:-1.31.1}"
VEIL_PROXY="${VEIL_PROXY_IMAGE:-veil.local/istio-proxy:$ISTIO_VERSION}"
NS=xds-fixtures
OUT="${MESH_FIXTURES_OUT:-$ROOT/tests/fixtures}/istio/$ISTIO_VERSION"
STAGE="$TMPDIR/istio-fixtures"
RC=0
# shellcheck source=tools/k8s/mesh-fixtures-lib.sh
. "$ROOT/tools/k8s/mesh-fixtures-lib.sh"

fail() { echo "  FAIL $*"; RC=1; }
retry() { # retry <seconds> <command...>
  local t="$1"; shift
  local end=$((SECONDS + t))
  while [ $SECONDS -lt $end ]; do "$@" >/dev/null 2>&1 && return 0; sleep 2; done
  return 1
}
apply() { kubectl -n "$1" apply -f - >/dev/null || fail "$1: apply ($2)"; } # apply <ns> <何を>
newns() { kubectl delete ns "$1" --wait=true >/dev/null 2>&1; kubectl create ns "$1" >/dev/null; }
dropns() { kubectl delete ns "$1" --wait=true --timeout=180s >/dev/null 2>&1 || fail "namespace $1 was not deleted"; }
ready() { # ready <ns>
  kubectl -n "$1" rollout status deploy --timeout=300s >/dev/null || { fail "$1: workloads not ready"; kubectl -n "$1" get pods; }
}
# record <ns> <Pod の selector> <場面>: 保存された応答と、読まない欄の警告の種類を置き場へ写す
record() {
  local ns="$1" dir="$STAGE/$3" pod f
  pod="$(kubectl -n "$ns" get pod -l "$2" -o name | head -1)"
  [ -n "$pod" ] || { fail "$3: no pod ($2)"; return; }
  mkdir -p "$dir"
  for f in $(kubectl -n "$ns" exec "$pod" -c istio-proxy -- ls /etc/istio/proxy/xds); do
    case "$f" in
      [0-9]*.pb) kubectl -n "$ns" exec "$pod" -c istio-proxy -- cat "/etc/istio/proxy/xds/$f" > "$dir/$f" || fail "$3: cannot copy $f" ;;
    esac
  done
  kubectl -n "$ns" logs "$pod" -c istio-proxy 2>/dev/null | fx_warnings > "$dir/warnings.txt" || true
  echo "$3: $(find "$dir" -name '*.pb' | wc -l) responses ($(du -sh "$dir" | cut -f1))"
  [ -n "$(find "$dir" -name '*-Listener.pb' -print -quit)" ] || fail "$3: no Listener response was recorded"
  echo "$3: error_state in config_dump: $(kubectl -n "$ns" exec "$pod" -c istio-proxy -- curl -s localhost:15000/config_dump 2>/dev/null | grep -c error_state)"
}
# expect <場面> <バイト列に在るはずの文字列> <何が>: 場面の設定が控えまで届いた事の確かめ
expect() {
  if grep -rqaF --include='*.pb' -- "$2" "$STAGE/$1"; then echo "  ok   $1: $3"; else fail "$1: $3 is not in the recorded responses"; fi
}

kubectl config use-context "kind-$CLUSTER" >/dev/null || exit 1
kind load docker-image --name "$CLUSTER" "$VEIL_PROXY" >/dev/null 2>&1
rm -rf "$STAGE"
if [ "${MESH_FIXTURES_CLEAN:-}" = 1 ]; then
  for ns in $(kubectl get ns -o name | sed 's|^namespace/||' | grep -E '^mesh-(stock|veil|mixed)(-|$)'); do
    kubectl delete ns "$ns" --wait=true --timeout=300s >/dev/null 2>&1 || echo "  warn namespace $ns was not deleted"
  done
  for a in jaeger prometheus kiali grafana; do
    kubectl -n istio-system delete deploy,svc "$a" --ignore-not-found >/dev/null 2>&1
  done
  kubectl -n istio-system delete svc jaeger-collector tracing --ignore-not-found >/dev/null 2>&1
fi
kubectl delete ns "$NS" --wait=true >/dev/null 2>&1
kubectl create ns "$NS" >/dev/null
kubectl label ns "$NS" istio-injection=enabled >/dev/null

# 先に設定を入れてから Pod を起こす（最初の応答に全部が入る）
cat <<EOF | kubectl -n "$NS" apply -f - >/dev/null
apiVersion: v1
kind: Service
metadata: {name: fortio}
spec:
  selector: {app: fortio}
  ports: [{name: http, port: 8080}, {name: grpc, port: 8079}, {name: tcp, port: 8078}]
---
apiVersion: v1
kind: Service
metadata: {name: whoami}
spec:
  selector: {app: whoami}
  ports: [{name: http, port: 80}]
---
apiVersion: networking.istio.io/v1
kind: DestinationRule
metadata: {name: fortio}
spec:
  host: fortio
  trafficPolicy:
    loadBalancer: {simple: LEAST_REQUEST}
    connectionPool:
      tcp: {maxConnections: 100}
      http: {http1MaxPendingRequests: 50, maxRequestsPerConnection: 10}
    outlierDetection: {consecutive5xxErrors: 3, interval: 5s, baseEjectionTime: 30s, maxEjectionPercent: 50}
  subsets:
  - {name: v1, labels: {version: v1}}
  - {name: v2, labels: {version: v2}}
---
apiVersion: networking.istio.io/v1
kind: DestinationRule
metadata: {name: whoami}
spec:
  host: whoami
  trafficPolicy:
    loadBalancer:
      consistentHash: {httpHeaderName: x-user}
---
apiVersion: networking.istio.io/v1
kind: VirtualService
metadata: {name: fortio}
spec:
  hosts: [fortio]
  http:
  - match: [{headers: {x-canary: {exact: "1"}}}]
    route: [{destination: {host: fortio, subset: v2}}]
  - match: [{uri: {prefix: /fault}}]
    fault:
      delay: {percentage: {value: 50}, fixedDelay: 1s}
      abort: {percentage: {value: 10}, httpStatus: 503}
    route: [{destination: {host: fortio, subset: v1}}]
  - match: [{uri: {regex: "^/re/[0-9]+$"}}]
    rewrite: {uri: /echo}
    route: [{destination: {host: fortio, subset: v1}}]
  - route:
    - {destination: {host: fortio, subset: v1}, weight: 80}
    - {destination: {host: fortio, subset: v2}, weight: 20}
    timeout: 3s
    retries: {attempts: 3, perTryTimeout: 1s, retryOn: "5xx,reset,connect-failure"}
    mirror: {host: fortio, subset: v2}
    mirrorPercentage: {value: 25}
    headers:
      request: {set: {x-env: test}, remove: [x-debug]}
      response: {add: {x-served-by: veil}}
    corsPolicy:
      allowOrigins: [{exact: "https://a.example"}]
      allowMethods: [GET, POST]
      maxAge: 600s
---
apiVersion: networking.istio.io/v1
kind: ServiceEntry
metadata: {name: external}
spec:
  hosts: [api.example.com]
  location: MESH_EXTERNAL
  resolution: DNS
  ports: [{number: 443, name: tls, protocol: TLS}, {number: 80, name: http, protocol: HTTP}]
---
apiVersion: security.istio.io/v1
kind: PeerAuthentication
metadata: {name: whoami-strict}
spec:
  selector: {matchLabels: {app: whoami}}
  mtls: {mode: STRICT}
---
apiVersion: security.istio.io/v1
kind: AuthorizationPolicy
metadata: {name: whoami-allow}
spec:
  selector: {matchLabels: {app: whoami}}
  action: ALLOW
  rules:
  - from: [{source: {principals: ["cluster.local/ns/$NS/sa/client"]}}]
    to: [{operation: {methods: ["GET"], paths: ["/api/*"]}}]
    when: [{key: "request.headers[x-team]", values: ["blue"]}]
---
apiVersion: security.istio.io/v1
kind: AuthorizationPolicy
metadata: {name: whoami-deny}
spec:
  selector: {matchLabels: {app: whoami}}
  action: DENY
  rules:
  - to: [{operation: {paths: ["/admin*"]}}]
---
apiVersion: security.istio.io/v1
kind: RequestAuthentication
metadata: {name: whoami-jwt}
spec:
  selector: {matchLabels: {app: whoami}}
  jwtRules:
  - issuer: testing@secure.istio.io
    jwksUri: https://raw.githubusercontent.com/istio/istio/release-1.31/security/tools/jwt/samples/jwks.json
---
apiVersion: telemetry.istio.io/v1
kind: Telemetry
metadata: {name: mesh-default}
spec:
  accessLogging: [{providers: [{name: envoy}]}]
EOF

rec='proxy.istio.io/config: "{\"proxyMetadata\": {\"VEIL_MESH_XDS_RECORD\": \"/etc/istio/proxy/xds\"}}"'
cat <<EOF | kubectl -n "$NS" apply -f - >/dev/null
apiVersion: v1
kind: ServiceAccount
metadata: {name: client}
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: fortio-v1}
spec:
  selector: {matchLabels: {app: fortio, version: v1}}
  template:
    metadata: {labels: {app: fortio, version: v1}}
    spec:
      containers:
      - {name: fortio, image: fortio/fortio:latest, imagePullPolicy: IfNotPresent, args: ["server"]}
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: fortio-v2}
spec:
  selector: {matchLabels: {app: fortio, version: v2}}
  template:
    metadata: {labels: {app: fortio, version: v2}}
    spec:
      containers:
      - {name: fortio, image: fortio/fortio:latest, imagePullPolicy: IfNotPresent, args: ["server"]}
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: whoami}
spec:
  selector: {matchLabels: {app: whoami}}
  template:
    metadata:
      labels: {app: whoami}
      annotations: {sidecar.istio.io/proxyImage: $VEIL_PROXY, $rec}
    spec:
      containers:
      - {name: whoami, image: traefik/whoami:latest, imagePullPolicy: IfNotPresent}
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: client}
spec:
  selector: {matchLabels: {app: client}}
  template:
    metadata:
      labels: {app: client}
      annotations: {sidecar.istio.io/proxyImage: $VEIL_PROXY, $rec}
    spec:
      serviceAccountName: client
      containers:
      - {name: curl, image: curlimages/curl:latest, imagePullPolicy: IfNotPresent, command: ["sleep", "infinity"]}
EOF
kubectl -n "$NS" rollout status deploy --timeout=300s >/dev/null || { echo "workloads not ready"; exit 1; }
sleep 20
record "$NS" app=client client
record "$NS" app=whoami whoami
dropns "$NS"

# ---------------------------------------------------------------------------
# 以下の場面で使う部品
# ---------------------------------------------------------------------------
veil_ann="sidecar.istio.io/proxyImage: $VEIL_PROXY"
if ! kubectl get crd httproutes.gateway.networking.k8s.io >/dev/null 2>&1; then
  kubectl apply -f https://github.com/kubernetes-sigs/gateway-api/releases/download/v1.2.1/standard-install.yaml >/dev/null
fi
kubectl wait --for=condition=Established --timeout=120s crd/gateways.gateway.networking.k8s.io \
  crd/httproutes.gateway.networking.k8s.io crd/grpcroutes.gateway.networking.k8s.io >/dev/null || fail "Gateway API CRDs"
# mesh-e2e.sh の JWT の試験と同じ公開鍵（Istio の samples）
JWKS='{ "keys":[ {"e":"AQAB","kid":"DHFbpoIUqrY8t2zpA2qXfCmr5VO5ZEr4RzHU_-envvQ","kty":"RSA","n":"xAE7eB6qugXyCAG3yhh7pkDkT65pHymX-P7KfIupjf59vsdo91bSP9C8H07pSAGQO1MV_xFj9VswgsCg4R6otmg5PV2He95lZdHtOcU5DXIg_pbhLdKXbi66GlVeK6ABZOUW3WYtnNHD-91gVuoeJT_DwtGGcp4ignkgXfkiEm4sw-4sfb4qdt5oLbyVpmW6x9cfa7vs2WTfURiCrBoUqgBo_-4WTiULmmHSGZHOjzwa8WtrtOQGsAFjIbno85jp6MnGGGZPYZbDAa_b3y5u-YpW7ypZrvD8BgtKVjgtQgZhLAGezMt0ua3DRrWnKqTZ0BJ_EyxOGuHJrLsn00fnMQ"}]}'
# 試験用の使い捨ての鍵と証明書（SDS で渡るので控えには入らない）
CERTS="$TMPDIR/xds-certs"
mkdir -p "$CERTS"
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 2 -subj "/CN=gw.example.com" \
  -addext "subjectAltName=DNS:gw.example.com" -keyout "$CERTS/gw.key" -out "$CERTS/gw.crt" 2>/dev/null

# backends <ns>: whoami（v1・v2）と fortio。サイドカーは veil（記録しない）
backends() {
  local v
  for v in v1 v2; do
    apply "$1" "whoami-$v" <<EOF
apiVersion: apps/v1
kind: Deployment
metadata: {name: whoami-$v}
spec:
  selector: {matchLabels: {app: whoami, version: $v}}
  template:
    metadata:
      labels: {app: whoami, version: $v}
      annotations: {$veil_ann}
    spec:
      containers: [{name: whoami, image: traefik/whoami:latest, imagePullPolicy: IfNotPresent}]
---
apiVersion: v1
kind: Service
metadata: {name: whoami-$v}
spec:
  selector: {app: whoami, version: $v}
  ports: [{name: http, port: 80}]
EOF
  done
  apply "$1" backends <<EOF
apiVersion: v1
kind: Service
metadata: {name: whoami}
spec:
  selector: {app: whoami}
  ports: [{name: http, port: 80}]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: fortio}
spec:
  selector: {matchLabels: {app: fortio}}
  template:
    metadata:
      labels: {app: fortio}
      annotations: {$veil_ann}
    spec:
      containers: [{name: fortio, image: fortio/fortio:latest, imagePullPolicy: IfNotPresent, args: ["server"]}]
---
apiVersion: v1
kind: Service
metadata: {name: fortio}
spec:
  selector: {app: fortio}
  ports: [{name: http, port: 8080}, {name: grpc, port: 8079}, {name: tcp, port: 8078}]
EOF
}

# ---------------------------------------------------------------------------
# sidecar-client・sidecar-server・wasm-server
# ---------------------------------------------------------------------------
P=xds-policy
newns "$P"
kubectl label ns "$P" istio-injection=enabled >/dev/null
apply "$P" "traffic policies" <<EOF
apiVersion: networking.istio.io/v1
kind: Sidecar
metadata: {name: default}
spec:
  egress: [{hosts: ["./*", "istio-system/*"]}]
---
apiVersion: networking.istio.io/v1
kind: DestinationRule
metadata: {name: fortio}
spec:
  host: fortio
  trafficPolicy:
    loadBalancer: {simple: LEAST_REQUEST}
    connectionPool:
      tcp: {maxConnections: 100, connectTimeout: 2s, tcpKeepalive: {time: 60s, interval: 10s, probes: 3}}
      http: {http1MaxPendingRequests: 100, http2MaxRequests: 100, maxRequestsPerConnection: 100, maxRetries: 10, idleTimeout: 30s, h2UpgradePolicy: UPGRADE}
    outlierDetection: {consecutive5xxErrors: 5, consecutiveGatewayErrors: 3, interval: 10s, baseEjectionTime: 30s, maxEjectionPercent: 50, minHealthPercent: 10}
    tls: {mode: ISTIO_MUTUAL}
    portLevelSettings:
    - port: {number: 8079}
      loadBalancer: {simple: ROUND_ROBIN}
  subsets:
  - {name: v1, labels: {version: v1}}
  - name: v2
    labels: {version: v2}
    trafficPolicy:
      loadBalancer: {consistentHash: {httpCookie: {name: veil-t9, ttl: 60s}}}
---
apiVersion: networking.istio.io/v1
kind: ServiceEntry
metadata: {name: external}
spec:
  hosts: [api.example.com]
  location: MESH_EXTERNAL
  resolution: DNS
  ports: [{number: 443, name: tls, protocol: TLS}, {number: 80, name: http, protocol: HTTP, targetPort: 443}]
---
apiVersion: networking.istio.io/v1
kind: DestinationRule
metadata: {name: external}
spec:
  host: api.example.com
  trafficPolicy:
    portLevelSettings:
    - port: {number: 80}
      tls: {mode: SIMPLE, sni: api.example.com}
---
apiVersion: networking.istio.io/v1
kind: ServiceEntry
metadata: {name: static}
spec:
  hosts: [static.example.com]
  location: MESH_EXTERNAL
  resolution: STATIC
  ports: [{number: 9000, name: tcp, protocol: TCP}]
  endpoints: [{address: 192.0.2.10}]
---
apiVersion: networking.istio.io/v1
kind: VirtualService
metadata: {name: fortio}
spec:
  hosts: [fortio]
  http:
  - match: [{headers: {x-canary: {exact: "1"}}}]
    route: [{destination: {host: fortio, subset: v2}}]
  - match: [{uri: {prefix: /old}}]
    redirect: {uri: /new, redirectCode: 301}
  - match: [{uri: {exact: /direct}}]
    directResponse: {status: 200, body: {string: veil-t9-direct}}
  - match: [{uri: {prefix: /fault}}]
    fault:
      delay: {percentage: {value: 50}, fixedDelay: 1s}
      abort: {percentage: {value: 10}, httpStatus: 503}
    route: [{destination: {host: fortio, subset: v1}}]
  - match: [{uri: {prefix: /re/}}]
    rewrite: {uriRegexRewrite: {match: "^/re/([0-9]+)$", rewrite: '/echo?id=\1'}}
    route: [{destination: {host: fortio, subset: v1}}]
  # 重みつき宛先の authority の書き換え（istiod は ClusterWeight.host_rewrite_literal にする。B-1187）
  - match: [{uri: {prefix: /authority}}]
    route:
    - destination: {host: fortio, subset: v1}
      weight: 50
      headers: {request: {set: {":authority": v1.example}}}
    - destination: {host: fortio, subset: v2}
      weight: 50
      headers: {request: {set: {Host: v2.example}}}
  - route:
    - {destination: {host: fortio, subset: v1}, weight: 80}
    - {destination: {host: fortio, subset: v2}, weight: 20}
    timeout: 3s
    retries: {attempts: 3, perTryTimeout: 1s, retryOn: "5xx,reset,connect-failure", retryRemoteLocalities: true}
    mirrors: [{destination: {host: fortio, subset: v2}, percentage: {value: 25}}]
    headers:
      request: {set: {x-env: test}, add: {x-hop: a}, remove: [x-debug]}
      response: {set: {x-served-by: veil}, remove: [x-internal]}
EOF
apply "$P" "security policies" <<EOF
apiVersion: security.istio.io/v1
kind: PeerAuthentication
metadata: {name: default}
spec: {mtls: {mode: STRICT}}
---
# 1 つのポートだけ DISABLE（istiod はそのポートの ListenerFilter.filter_disabled を出す。B-1186）
apiVersion: security.istio.io/v1
kind: PeerAuthentication
metadata: {name: fortio-ports}
spec:
  selector: {matchLabels: {app: fortio}}
  mtls: {mode: STRICT}
  portLevelMtls:
    8078: {mode: DISABLE}
    8079: {mode: PERMISSIVE}
---
apiVersion: security.istio.io/v1
kind: RequestAuthentication
metadata: {name: fortio-jwt}
spec:
  selector: {matchLabels: {app: fortio}}
  jwtRules:
  - issuer: testing@secure.istio.io
    audiences: [veil-t9]
    jwks: '$JWKS'
    fromHeaders: [{name: x-jwt, prefix: "Bearer "}]
    forwardOriginalToken: true
    outputClaimToHeaders: [{header: x-jwt-sub, claim: sub}]
---
apiVersion: security.istio.io/v1
kind: AuthorizationPolicy
metadata: {name: fortio-allow}
spec:
  selector: {matchLabels: {app: fortio}}
  action: ALLOW
  rules:
  - from:
    - source: {principals: ["cluster.local/ns/$P/sa/client"], namespaces: ["$P"]}
    to:
    - operation: {methods: ["GET", "POST"], paths: ["/echo*", "/a/{*}/b"], ports: ["8080"], hosts: ["fortio*"]}
    when:
    - {key: "request.headers[x-team]", values: ["blue"]}
  - from:
    - source: {requestPrincipals: ["testing@secure.istio.io/*"]}
    when:
    - {key: "request.auth.claims[groups]", values: ["group1"]}
  - to:
    - operation: {ports: ["8078", "8079"]}
---
apiVersion: security.istio.io/v1
kind: AuthorizationPolicy
metadata: {name: fortio-deny}
spec:
  selector: {matchLabels: {app: fortio}}
  action: DENY
  rules:
  - from: [{source: {notNamespaces: ["$P"], ipBlocks: ["192.0.2.0/24"]}}]
    to: [{operation: {paths: ["/admin*"], notMethods: ["GET"]}}]
---
apiVersion: security.istio.io/v1
kind: AuthorizationPolicy
metadata:
  name: fortio-dryrun
  annotations: {istio.io/dry-run: "true"}
spec:
  selector: {matchLabels: {app: fortio}}
  action: DENY
  rules:
  - to: [{operation: {paths: ["/dryrun"]}}]
---
apiVersion: telemetry.istio.io/v1
kind: Telemetry
metadata: {name: policy}
spec:
  accessLogging: [{providers: [{name: envoy}]}]
  tracing:
  - providers: [{name: zipkin}]
    randomSamplingPercentage: 50
    customTags: {veil-t9: {literal: {value: fixtures}}}
  metrics:
  - providers: [{name: prometheus}]
    overrides:
    - match: {metric: REQUEST_COUNT}
      tagOverrides: {request_method: {value: request.method}}
---
# mesh-e2e.sh の wasm の試験と同じモジュール
apiVersion: extensions.istio.io/v1alpha1
kind: WasmPlugin
metadata: {name: basic-auth}
spec:
  selector: {matchLabels: {app: wasm}}
  url: oci://ghcr.io/istio-ecosystem/wasm-extensions/basic_auth:1.12.0
  phase: AUTHN
  pluginConfig:
    basic_auth_rules:
    - prefix: "/"
      request_methods: ["GET", "POST"]
      credentials: ["veil-t9:veil-t9-marker"]
EOF
rec="proxy.istio.io/config: '{\"proxyMetadata\": {\"VEIL_MESH_XDS_RECORD\": \"/etc/istio/proxy/xds\"}}'"
apply "$P" workloads <<EOF
apiVersion: v1
kind: ServiceAccount
metadata: {name: client}
---
apiVersion: v1
kind: Service
metadata: {name: fortio}
spec:
  selector: {app: fortio}
  ports: [{name: http, port: 8080}, {name: grpc, port: 8079}, {name: tcp, port: 8078}]
---
apiVersion: v1
kind: Service
metadata: {name: wasm}
spec:
  selector: {app: wasm}
  ports: [{name: http, port: 80}]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: fortio-v1}
spec:
  selector: {matchLabels: {app: fortio, version: v1}}
  template:
    metadata:
      labels: {app: fortio, version: v1}
      annotations: {$veil_ann, $rec}
    spec:
      containers: [{name: fortio, image: fortio/fortio:latest, imagePullPolicy: IfNotPresent, args: ["server"]}]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: fortio-v2}
spec:
  selector: {matchLabels: {app: fortio, version: v2}}
  template:
    metadata:
      labels: {app: fortio, version: v2}
      annotations: {$veil_ann}
    spec:
      containers: [{name: fortio, image: fortio/fortio:latest, imagePullPolicy: IfNotPresent, args: ["server"]}]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: wasm}
spec:
  selector: {matchLabels: {app: wasm}}
  template:
    metadata:
      labels: {app: wasm}
      annotations: {$veil_ann, $rec}
    spec:
      containers: [{name: whoami, image: traefik/whoami:latest, imagePullPolicy: IfNotPresent}]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: client}
spec:
  selector: {matchLabels: {app: client}}
  template:
    metadata:
      labels: {app: client}
      annotations: {$veil_ann, $rec}
    spec:
      serviceAccountName: client
      containers: [{name: curl, image: curlimages/curl:latest, imagePullPolicy: IfNotPresent, command: ["sleep", "infinity"]}]
EOF
ready "$P"
# ECDS は、pilot-agent がモジュールを取ってから届く
pod="$(kubectl -n "$P" get pod -l app=wasm -o name | head -1)"
retry 180 sh -c "kubectl -n $P exec $pod -c istio-proxy -- ls /etc/istio/proxy/xds | grep -q TypedExtensionConfig" \
  || fail "wasm-server: no ECDS response after 180s"
sleep 20
record "$P" app=client sidecar-client
record "$P" app=fortio,version=v1 sidecar-server
record "$P" app=wasm wasm-server
expect sidecar-client v1.example "the weighted destination authority"
expect sidecar-client veil-t9-direct "the direct response route"
expect sidecar-server UriTemplateMatch "the {*} path of the AuthorizationPolicy"
expect wasm-server basic_auth "the WasmPlugin configuration"
dropns "$P"

# ---------------------------------------------------------------------------
# gapi-gateway
# ---------------------------------------------------------------------------
G=xds-gapi
newns "$G"
kubectl label ns "$G" istio-injection=enabled >/dev/null
backends "$G"
kubectl -n "$G" create secret tls gw-cert --cert="$CERTS/gw.crt" --key="$CERTS/gw.key" >/dev/null || fail "gapi: secret"
apply "$G" gateway <<EOF
apiVersion: v1
kind: ConfigMap
metadata: {name: gapi-options}
data:
  deployment: |
    spec:
      template:
        spec:
          containers:
          - name: istio-proxy
            image: $VEIL_PROXY
            imagePullPolicy: IfNotPresent
            env:
            - {name: VEIL_MESH_XDS_RECORD, value: /etc/istio/proxy/xds}
---
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {name: gapi}
spec:
  gatewayClassName: istio
  infrastructure:
    annotations: {proxy.istio.io/config: '{"connectionSettings": {"profile": "EDGE"}}'}
    parametersRef: {group: "", kind: ConfigMap, name: gapi-options}
  listeners:
  - {name: http, port: 80, protocol: HTTP, hostname: gw.example.com, allowedRoutes: {namespaces: {from: Same}}}
  # GRPCRoute は、HTTPRoute と hostname の重ならない受け口に付ける
  - {name: grpc, port: 8081, protocol: HTTP, hostname: grpc.example.com, allowedRoutes: {namespaces: {from: Same}}}
  - name: https
    port: 443
    protocol: HTTPS
    hostname: gw.example.com
    tls: {mode: Terminate, certificateRefs: [{name: gw-cert}]}
    allowedRoutes: {namespaces: {from: Same}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: redirect}
spec:
  parentRefs: [{name: gapi, sectionName: http}]
  rules:
  - filters:
    - type: RequestRedirect
      requestRedirect: {scheme: https, statusCode: 301}
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: app}
spec:
  parentRefs: [{name: gapi, sectionName: https}]
  rules:
  - matches: [{path: {type: PathPrefix, value: /app}}]
    filters:
    - type: RequestHeaderModifier
      requestHeaderModifier: {set: [{name: x-gapi, value: "1"}], add: [{name: x-hop, value: a}], remove: [x-debug]}
    - type: ResponseHeaderModifier
      responseHeaderModifier: {set: [{name: x-served-by, value: veil}], remove: [x-internal]}
    - type: URLRewrite
      urlRewrite: {path: {type: ReplacePrefixMatch, replacePrefixMatch: /}}
    timeouts: {request: 5s, backendRequest: 2s}
    backendRefs:
    - name: whoami-v1
      port: 80
      weight: 80
      filters:
      - type: RequestHeaderModifier
        requestHeaderModifier: {set: [{name: x-backend, value: v1}]}
    - {name: whoami-v2, port: 80, weight: 20}
  - matches: [{method: GET, path: {type: Exact, value: /mirror}, headers: [{name: x-t9, value: "1"}], queryParams: [{name: q, value: "1"}]}]
    filters:
    - type: RequestMirror
      requestMirror: {backendRef: {name: whoami-v2, port: 80}}
    backendRefs: [{name: whoami, port: 80}]
  - matches: [{path: {type: PathPrefix, value: /host}}]
    filters:
    - type: URLRewrite
      urlRewrite: {hostname: rewritten.example}
    backendRefs: [{name: whoami, port: 80}]
---
apiVersion: gateway.networking.k8s.io/v1
kind: GRPCRoute
metadata: {name: grpc}
spec:
  parentRefs: [{name: gapi, sectionName: grpc}]
  rules:
  - matches: [{method: {service: fgrpc.PingServer, method: Ping}}]
    backendRefs: [{name: fortio, port: 8079}]
---
apiVersion: security.istio.io/v1
kind: RequestAuthentication
metadata: {name: gapi-jwt}
spec:
  targetRefs: [{group: gateway.networking.k8s.io, kind: Gateway, name: gapi}]
  jwtRules:
  - issuer: testing@secure.istio.io
    jwks: '$JWKS'
---
apiVersion: security.istio.io/v1
kind: AuthorizationPolicy
metadata: {name: gapi-deny}
spec:
  targetRefs: [{group: gateway.networking.k8s.io, kind: Gateway, name: gapi}]
  action: DENY
  rules:
  - to: [{operation: {paths: ["/admin*"]}}]
EOF
retry 180 kubectl -n "$G" get deploy gapi-istio || fail "gapi: the gateway deployment was not created"
ready "$G"
sleep 20
record "$G" gateway.networking.k8s.io/gateway-name=gapi gapi-gateway
expect gapi-gateway gw.example.com "the Gateway listener"
expect gapi-gateway x-gapi "the HTTPRoute header modifier"
# EDGE の既定が istiod の生成に効いた事（istiod の側の設定を見る。控えには列挙の番号で入る）
pod="$(kubectl -n "$G" get pod -l gateway.networking.k8s.io/gateway-name=gapi -o name | head -1)"
if [ "$(kubectl -n istio-system exec deploy/istiod -- pilot-discovery request GET "/debug/config_dump?proxyID=${pod#pod/}.$G" 2>/dev/null | grep -c REJECT_REQUEST)" -ge 1 ]; then
  echo "  ok   gapi-gateway: istiod applied the EDGE profile"
else
  fail "gapi-gateway: istiod did not apply the EDGE profile (no REJECT_REQUEST)"
fi
dropns "$G"

# ---------------------------------------------------------------------------
# ingress-gateway
# ---------------------------------------------------------------------------
I=xds-ingress
newns "$I"
kubectl label ns "$I" istio-injection=enabled >/dev/null
backends "$I"
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 2 -subj "/CN=gw-ca" \
  -keyout "$CERTS/ca.key" -out "$CERTS/ca.crt" 2>/dev/null
kubectl -n "$I" create secret tls gw-cert --cert="$CERTS/gw.crt" --key="$CERTS/gw.key" >/dev/null || fail "ingress: secret"
kubectl -n "$I" create secret generic gw-mtls --from-file=tls.crt="$CERTS/gw.crt" --from-file=tls.key="$CERTS/gw.key" \
  --from-file=ca.crt="$CERTS/ca.crt" >/dev/null || fail "ingress: mtls secret"
apply "$I" ingress <<EOF
apiVersion: v1
kind: ServiceAccount
metadata: {name: ingress}
---
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata: {name: ingress-sds}
rules:
- apiGroups: [""]
  resources: [secrets]
  verbs: [get, watch, list]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata: {name: ingress-sds}
roleRef: {apiGroup: rbac.authorization.k8s.io, kind: Role, name: ingress-sds}
subjects: [{kind: ServiceAccount, name: ingress}]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: ingress}
spec:
  selector: {matchLabels: {istio: ingress-$I}}
  template:
    metadata:
      annotations: {inject.istio.io/templates: gateway, $veil_ann, $rec}
      labels: {istio: ingress-$I, sidecar.istio.io/inject: "true"}
    spec:
      serviceAccountName: ingress
      containers:
      - {name: istio-proxy, image: auto, imagePullPolicy: IfNotPresent}
---
apiVersion: networking.istio.io/v1
kind: Gateway
metadata: {name: gw}
spec:
  selector: {istio: ingress-$I}
  servers:
  - port: {number: 8080, name: http, protocol: HTTP}
    hosts: ["*"]
  - port: {number: 8081, name: http-redirect, protocol: HTTP}
    hosts: ["redirect.example.com"]
    tls: {httpsRedirect: true}
  - port: {number: 8443, name: https, protocol: HTTPS}
    hosts: ["gw.example.com"]
    tls: {mode: SIMPLE, credentialName: gw-cert, minProtocolVersion: TLSV1_2}
  - port: {number: 8444, name: https-mutual, protocol: HTTPS}
    hosts: ["gw.example.com"]
    tls: {mode: MUTUAL, credentialName: gw-mtls}
  - port: {number: 8445, name: tls-passthrough, protocol: TLS}
    hosts: ["pass.example.com"]
    tls: {mode: PASSTHROUGH}
---
apiVersion: networking.istio.io/v1
kind: DestinationRule
metadata: {name: whoami}
spec:
  host: whoami
  subsets:
  - {name: v1, labels: {version: v1}}
  - {name: v2, labels: {version: v2}}
---
apiVersion: networking.istio.io/v1
kind: VirtualService
metadata: {name: via-gw}
spec:
  hosts: ["*"]
  gateways: [gw]
  http:
  - match: [{uri: {prefix: /cors}}]
    corsPolicy:
      allowOrigins:
      - {exact: "https://a.example"}
      - {prefix: "https://b."}
      - {regex: "https://[a-z]+\\\\.c\\\\.example"}
      allowMethods: [GET, POST]
      allowHeaders: [x-t9]
      exposeHeaders: [x-served-by]
      maxAge: 600s
      allowCredentials: true
      unmatchedPreflights: IGNORE
    route: [{destination: {host: whoami}}]
  - match: [{uri: {prefix: /fault}}]
    fault:
      delay: {percentage: {value: 50}, fixedDelay: 1s}
      abort: {percentage: {value: 10}, httpStatus: 503}
    route: [{destination: {host: whoami}}]
  - match: [{uri: {prefix: /rewrite}}]
    rewrite: {uri: /echo, authority: rewritten.example}
    route: [{destination: {host: fortio, port: {number: 8080}}}]
  - route:
    - destination: {host: whoami, subset: v1}
      weight: 80
      headers: {request: {set: {x-backend: v1}}}
    - {destination: {host: whoami, subset: v2}, weight: 20}
    timeout: 3s
    retries: {attempts: 3, perTryTimeout: 1s, retryOn: "gateway-error,connect-failure,refused-stream", retryIgnorePreviousHosts: true}
    mirror: {host: whoami, subset: v2}
    mirrorPercentage: {value: 50}
---
apiVersion: networking.istio.io/v1
kind: VirtualService
metadata: {name: via-gw-tls}
spec:
  hosts: ["pass.example.com"]
  gateways: [gw]
  tls:
  - match: [{port: 8445, sniHosts: ["pass.example.com"]}]
    route: [{destination: {host: whoami, port: {number: 80}}}]
EOF
ready "$I"
sleep 20
record "$I" "istio=ingress-$I" ingress-gateway
expect ingress-gateway https://a.example "the VirtualService corsPolicy"
expect ingress-gateway rewritten.example "the VirtualService rewrite"
expect ingress-gateway pass.example.com "the TLS passthrough server"
dropns "$I"

# ---------------------------------------------------------------------------
# waypoint（ambient）
# ---------------------------------------------------------------------------
W=xds-waypoint
newns "$W"
kubectl label ns "$W" istio.io/dataplane-mode=ambient >/dev/null
for v in v1 v2; do
  apply "$W" "whoami-$v" <<EOF
apiVersion: apps/v1
kind: Deployment
metadata: {name: whoami-$v}
spec:
  selector: {matchLabels: {app: whoami, version: $v}}
  template:
    metadata: {labels: {app: whoami, version: $v}}
    spec:
      containers: [{name: whoami, image: traefik/whoami:latest, imagePullPolicy: IfNotPresent}]
---
apiVersion: v1
kind: Service
metadata: {name: whoami-$v}
spec:
  selector: {app: whoami, version: $v}
  ports: [{name: http, port: 80}]
EOF
done
apply "$W" waypoint <<EOF
apiVersion: v1
kind: Service
metadata: {name: whoami}
spec:
  selector: {app: whoami}
  ports: [{name: http, port: 80}]
---
apiVersion: v1
kind: ServiceAccount
metadata: {name: client}
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: client}
spec:
  selector: {matchLabels: {app: client}}
  template:
    metadata: {labels: {app: client}}
    spec:
      serviceAccountName: client
      containers: [{name: curl, image: curlimages/curl:latest, imagePullPolicy: IfNotPresent, command: ["sleep", "infinity"]}]
---
apiVersion: v1
kind: ConfigMap
metadata: {name: waypoint-image}
data:
  deployment: |
    spec:
      template:
        spec:
          containers:
          - name: istio-proxy
            image: $VEIL_PROXY
            imagePullPolicy: IfNotPresent
            env:
            - {name: VEIL_MESH_XDS_RECORD, value: /etc/istio/proxy/xds}
---
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata:
  name: waypoint
  labels: {istio.io/waypoint-for: service}
spec:
  gatewayClassName: istio-waypoint
  infrastructure:
    parametersRef: {group: "", kind: ConfigMap, name: waypoint-image}
  listeners:
  - {name: mesh, port: 15008, protocol: HBONE}
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: whoami}
spec:
  parentRefs: [{group: "", kind: Service, name: whoami, port: 80}]
  rules:
  - matches: [{headers: [{name: x-canary, value: "1"}]}]
    backendRefs: [{name: whoami-v2, port: 80}]
  - filters:
    - type: RequestHeaderModifier
      requestHeaderModifier: {set: [{name: x-waypoint, value: "1"}]}
    timeouts: {request: 5s}
    backendRefs: [{name: whoami-v1, port: 80, weight: 90}, {name: whoami-v2, port: 80, weight: 10}]
---
apiVersion: networking.istio.io/v1
kind: DestinationRule
metadata: {name: whoami}
spec:
  host: whoami
  trafficPolicy:
    connectionPool: {tcp: {maxConnections: 100}, http: {http2MaxRequests: 100}}
    outlierDetection: {consecutive5xxErrors: 3, interval: 5s, baseEjectionTime: 30s}
---
apiVersion: security.istio.io/v1
kind: RequestAuthentication
metadata: {name: waypoint-jwt}
spec:
  targetRefs: [{group: gateway.networking.k8s.io, kind: Gateway, name: waypoint}]
  jwtRules:
  - issuer: testing@secure.istio.io
    jwks: '$JWKS'
---
apiVersion: security.istio.io/v1
kind: AuthorizationPolicy
metadata: {name: whoami-l7}
spec:
  targetRefs: [{kind: Service, group: "", name: whoami}]
  action: ALLOW
  rules:
  - from: [{source: {principals: ["cluster.local/ns/$W/sa/client"]}}]
    to: [{operation: {methods: ["GET"]}}]
EOF
kubectl label ns "$W" istio.io/use-waypoint=waypoint >/dev/null
retry 180 kubectl -n "$W" get deploy waypoint || fail "waypoint: the deployment was not created"
ready "$W"
retry 90 kubectl -n "$W" exec deploy/client -- curl -sf -m 5 http://whoami/ || fail "waypoint: client -> whoami does not answer"
sleep 20
record "$W" gateway.networking.k8s.io/gateway-name=waypoint waypoint
expect waypoint x-waypoint "the waypoint HTTPRoute"
dropns "$W"

fx_publish "$STAGE" "$OUT" || RC=1
exit $RC
