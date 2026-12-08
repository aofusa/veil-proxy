#!/usr/bin/env bash
# container_security テスト共通ヘルパ（docker コマンドのみ使用）
set -euo pipefail

LIB_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${LIB_DIR}/../../.." && pwd)"
DOCKER_DIR="${REPO_ROOT}/docker"
# shellcheck source=capabilities.sh
source "${LIB_DIR}/capabilities.sh"

# テスト用リソース名（衝突回避のためプレフィックス付き）
export NET_NAME="${NET_NAME:-veil-sec-test-net}"
export VEIL_CONTAINER="${VEIL_CONTAINER:-veil-sec-proxy}"
export HARNESS_CONTAINER="${HARNESS_CONTAINER:-veil-sec-harness}"
export TRIVY_CONTAINER="${TRIVY_CONTAINER:-veil-sec-trivy}"
export VEIL_IMAGE="${VEIL_IMAGE:-veil:glibc}"
export HARNESS_IMAGE="${HARNESS_IMAGE:-veil-sec-harness:local}"
export RESULTS_DIR="${RESULTS_DIR:-${REPO_ROOT}/tools/container_security/results}"
export BACKEND_CONTAINER="${BACKEND_CONTAINER:-veil-sec-backend}"
export TOXIPROXY_CONTAINER="${TOXIPROXY_CONTAINER:-veil-sec-toxiproxy}"
export CHAOS_TIMEOUT_SEC="${CHAOS_TIMEOUT_SEC:-300}"
# docker build の上限（秒）。ハーネスイメージは Rust のツールのビルドを含み、キャッシュ無しで数分〜十数分かかる。
# その倍以上の余裕を見る。止まったビルドでジョブの時間切れ（120 分）まで待たないための上限（B-578）。
export DOCKER_BUILD_TIMEOUT_SEC="${DOCKER_BUILD_TIMEOUT_SEC:-1800}"
export RELOAD_POLL_ATTEMPTS="${RELOAD_POLL_ATTEMPTS:-30}"

log() {
    printf '[container_security] %s\n' "$*" >&2
}

die() {
    log "ERROR: $*"
    exit 1
}

# 飛ばしたフェーズの判定の行を、レポートへ上書きで書く（集計 lib/report.sh は「<判定の名前>: ok|FAIL|skipped (…)」の
# 行だけを見る。レポートの無いフェーズは失敗になるので、飛ばす分岐は必ずこれを呼ぶ）
write_skipped() { # write_skipped <レポートのファイル名> <判定の名前> <理由>
    mkdir -p "${RESULTS_DIR}"
    echo "$2: skipped ($3)" >"${RESULTS_DIR}/$1"
}

# 前回の実行のレポートを片付ける（results/ の最上位のファイルだけ。.gitkeep と、ビルドのキャッシュ・コーパス等の
# ディレクトリは残す）。results/ は実行ごとに空にならないので、片付けないと、今回走らなかったフェーズの前回の
# レポートを集計が読む
clear_previous_reports() {
    mkdir -p "${RESULTS_DIR}"
    find "${RESULTS_DIR}" -maxdepth 1 -type f ! -name .gitkeep -delete
}

require_docker() {
    command -v docker >/dev/null 2>&1 || die "docker が見つかりません"
    docker info >/dev/null 2>&1 || die "docker daemon に接続できません"
}

cleanup() {
    log "クリーンアップ中..."
    docker rm -f "${HARNESS_CONTAINER}" "${TRIVY_CONTAINER}" "${VEIL_CONTAINER}" \
        "${BACKEND_CONTAINER}" "${TOXIPROXY_CONTAINER}" 2>/dev/null || true
    docker network rm "${NET_NAME}" 2>/dev/null || true
}

wait_with_timeout() {
    local pid="$1"
    local timeout_sec="$2"
    local label="${3:-process}"
    local elapsed=0
    while kill -0 "${pid}" 2>/dev/null; do
        if [[ "${elapsed}" -ge "${timeout_sec}" ]]; then
            log "ERROR: ${label} が ${timeout_sec}s でタイムアウト — 強制終了"
            kill -TERM "${pid}" 2>/dev/null || true
            sleep 2
            kill -KILL "${pid}" 2>/dev/null || true
            return 1
        fi
        sleep 1
        elapsed=$((elapsed + 1))
    done
    wait "${pid}"
}

resolve_veil_host() {
    docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "${VEIL_CONTAINER}" 2>/dev/null
}

wait_veil_healthy() {
    local attempts="${1:-60}"
    local veil_host
    veil_host="$(resolve_veil_host)"
    [[ -n "${veil_host}" ]] || die "Veil コンテナ IP を取得できません"
    local i
    for ((i = 1; i <= attempts; i++)); do
        if docker run --rm \
            --network "${NET_NAME}" \
            -e "VEIL_HOST=${veil_host}" \
            "${HARNESS_IMAGE}" \
            health >/dev/null 2>&1; then
            log "Veil が応答可能 (${i}/${attempts})"
            return 0
        fi
        sleep 1
    done
    die "Veil が起動しませんでした"
}

start_network() {
    if ! docker network inspect "${NET_NAME}" >/dev/null 2>&1; then
        docker network create "${NET_NAME}" >/dev/null
        log "ネットワーク作成: ${NET_NAME}"
    fi
}

build_harness_image() {
    log "ハーネスイメージをビルド: ${HARNESS_IMAGE}"
    # timeout は docker クライアントを止めて、止まったビルドをこの段の失敗にする（buildx の孤児が残る場合は後始末に任せる）。
    # 終了コード 124 は時間切れ、137 は TERM の 30 秒後の KILL。
    local rc=0
    timeout --kill-after=30 "${DOCKER_BUILD_TIMEOUT_SEC}" docker build \
        -t "${HARNESS_IMAGE}" \
        -f "${REPO_ROOT}/tools/container_security/harness/Dockerfile" \
        "${REPO_ROOT}/tools/container_security/harness" \
        || rc=$?
    case "${rc}" in
        0) ;;
        124 | 137) die "ハーネスイメージのビルドが ${DOCKER_BUILD_TIMEOUT_SEC} 秒で終わらず、打ち切りました（DOCKER_BUILD_TIMEOUT_SEC で変えられます）: ${HARNESS_IMAGE}" ;;
        *) die "ハーネスイメージのビルドに失敗しました（終了コード ${rc}）: ${HARNESS_IMAGE}" ;;
    esac
}

prepare_veil_test_config() {
    local src="${REPO_ROOT}/tools/container_security/fixtures/veil-config.toml"
    local dst="${RESULTS_DIR}/veil-config.runtime.toml"
    [[ -f "${src}" ]] || die "テスト用設定が見つかりません: ${src}"
    mkdir -p "${RESULTS_DIR}"
    cp "${src}" "${dst}"

    # Landlock 下では glibc の NSS が /usr 配下を参照する。Docker DNS ホスト名は
    # 起動時に IP へ置換して上流接続の安定性を確保する（F-53 Toxiproxy 経路）。
    if docker inspect "${TOXIPROXY_CONTAINER}" >/dev/null 2>&1; then
        local toxi_ip
        toxi_ip=$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' \
            "${TOXIPROXY_CONTAINER}" 2>/dev/null || true)
        if [[ -n "${toxi_ip}" ]]; then
            sed -i "s|veil-sec-toxiproxy|${toxi_ip}|g" "${dst}"
            log "Toxiproxy ホスト名を IP 指定に置換: ${toxi_ip}"
        fi
    else
        # Toxiproxy 未起動（SKIP_TOXIPROXY 等）でも L4 リスナーが立つようループバックへ置換
        sed -i "s|veil-sec-toxiproxy:8480|127.0.0.1:1|g" "${dst}"
        sed -i "s|veil-sec-toxiproxy|127.0.0.1|g" "${dst}"
        log "Toxiproxy 未起動: upstream を 127.0.0.1 へ置換（L4 起動安定化）"
    fi
    echo "${dst}"
}

start_veil_container() {
    local seccomp_path="${DOCKER_DIR}/assets/security/seccomp.json"
    [[ -f "${seccomp_path}" ]] || die "seccomp プロファイルが見つかりません: ${seccomp_path}"
    [[ -f "${DOCKER_DIR}/assets/ssl/cert.pem" ]] || die "TLS 証明書が見つかりません。docker/README.md を参照して生成してください"
    local test_config
    test_config="$(prepare_veil_test_config)"

    local wasm_dir="${REPO_ROOT}/tests/fixtures/wasm"
    local -a wasm_mount=()
    if [[ -d "${wasm_dir}" ]] && [[ -f "${wasm_dir}/header_filter.wasm" ]]; then
        wasm_mount=(-v "${wasm_dir}:/etc/veil/wasm:ro")
        log "WASM モジュールをマウント: ${wasm_dir}"
        if [[ ! -f "${wasm_dir}/fuel_burner.wasm" ]]; then
            log "警告: fuel_burner.wasm 未検出。W-06 プローブが失敗する可能性があります"
        fi
    else
        log "警告: WASM モジュール未検出 (${wasm_dir})。wasm_security プローブはスキップされる可能性があります"
    fi

    log "Veil コンテナ起動: ${VEIL_CONTAINER} (${VEIL_IMAGE})"
    docker run -d \
        --name "${VEIL_CONTAINER}" \
        --network "${NET_NAME}" \
        --network-alias veil-proxy \
        --hostname veil-proxy \
        --read-only \
        --tmpfs /var/cache/veil:rw,noexec,nosuid,uid=65532,gid=65532,size=512m \
        --tmpfs /var/tmp/veil:rw,noexec,nosuid,uid=65532,gid=65532,size=256m \
        -v "${test_config}:/etc/veil/conf.d/config.toml:ro" \
        -v "${DOCKER_DIR}/assets/ssl:/etc/veil/ssl:ro" \
        -v "${DOCKER_DIR}/assets/www:/var/www:ro" \
        "${wasm_mount[@]}" \
        --security-opt "seccomp=${seccomp_path}" \
        "${VEIL_IMAGE}" >/dev/null
}

run_harness() {
    local phase="$1"
    shift
    local veil_host
    veil_host="$(resolve_veil_host)"
    [[ -n "${veil_host}" ]] || die "Veil コンテナ IP を取得できません (${phase})"
    log "ハーネス実行: ${phase} (veil=${veil_host})"
    mkdir -p "${RESULTS_DIR}"
    docker run --rm \
        --name "${HARNESS_CONTAINER}-${phase}" \
        --network "${NET_NAME}" \
        -e "VEIL_HOST=${veil_host}" \
        -e "VEIL_HTTP_PORT=8443" \
        -e "VEIL_HTTPS_PORT=443" \
        -e "VEIL_H2C_PORT=8443" \
        -e "VEIL_L4_PORT=4443" \
        -e "VEIL_HTTP3_PORT=443" \
        -e "ADMIN_SECRET=${ADMIN_SECRET:-veil-sec-test-admin}" \
        -e "H2SPEC_FULL=${H2SPEC_FULL:-0}" \
        -e "H2SPEC_STRICT=${H2SPEC_STRICT:-0}" \
        -e "H2SPEC_TIMEOUT=${H2SPEC_TIMEOUT:-30}" \
        -e "H3SPEC_STRICT=${H3SPEC_STRICT:-0}" \
        -e "H3SPEC_REQUIRED=${H3SPEC_REQUIRED:-0}" \
        -e "TOXIPROXY_HOST=${TOXIPROXY_CONTAINER}" \
        -e "SKIP_TESTSSL=${SKIP_TESTSSL:-0}" \
        -e "PHASE=${phase}" \
        -v "${RESULTS_DIR}:/results:rw" \
        "${HARNESS_IMAGE}" \
        "$@"
}

inspect_container_security() {
    local out="${RESULTS_DIR}/container_inspect.json"
    docker inspect "${VEIL_CONTAINER}" >"${out}"
    log "コンテナ inspect 結果: ${out}"
}