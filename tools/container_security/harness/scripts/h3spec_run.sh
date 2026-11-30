#!/usr/bin/env bash
# h3spec による HTTP/3 / QUIC 準拠テスト（F-94）
# h2spec_run.sh と同等のゲート運用。CI 組み込みは F-95。
set -euo pipefail

VEIL_HOST="${VEIL_HOST:-veil-proxy}"
VEIL_HTTP3_PORT="${VEIL_HTTP3_PORT:-443}"
VEIL_HTTPS_PORT="${VEIL_HTTPS_PORT:-443}"
# H3SPEC_TIMEOUT: h3spec 全体の上限（秒）。H3SPEC_CASE_TIMEOUT_MS: 1 ケースの応答待ち（ms）。
# 1 ケースの待ちを全体と同じ値にすると、応答を返さないケース（＝サーバが黙って捨てるのが
# 正しい挙動のものを含む）1 件で全体が打ち切られ、残りのケースが一度も走らない。
H3SPEC_TIMEOUT="${H3SPEC_TIMEOUT:-300}"
H3SPEC_CASE_TIMEOUT_MS="${H3SPEC_CASE_TIMEOUT_MS:-3000}"
# H3SPEC_STRICT=1: 既知の失敗の一覧（h3spec_known_failures.txt）の外の失敗・件数の不足・要約の行が無いこと・
# タイムアウトをゲート失敗にする（既定 0 = 観測＋post-health のみ）
H3SPEC_STRICT="${H3SPEC_STRICT:-0}"
# H3SPEC_REQUIRED=1: バイナリ未導入を失敗にする（既定 0 = SKIP）
H3SPEC_REQUIRED="${H3SPEC_REQUIRED:-0}"
# 出力先と既知の失敗の一覧（自己試験が差し替える）
RESULTS="${H3SPEC_REPORT:-/results/h3spec_report.txt}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
H3SPEC_KNOWN_FAILURES="${H3SPEC_KNOWN_FAILURES:-${SCRIPT_DIR}/h3spec_known_failures.txt}"
# shellcheck source=h3spec_verdict.sh
source "${SCRIPT_DIR}/h3spec_verdict.sh"

mkdir -p "$(dirname "${RESULTS}")"
: >"${RESULTS}"

log() {
    printf '%s\n' "$*" | tee -a "${RESULTS}"
}

check_tls_health() {
    local label="$1"
    local code
    code=$(curl -sk -o /dev/null -w "%{http_code}" --max-time 5 \
        "https://${VEIL_HOST}:${VEIL_HTTPS_PORT}/" 2>/dev/null || echo "000")
    if [[ "${code}" == "200" ]]; then
        log "PASS ${label}: tls_health=200"
        return 0
    fi
    log "FAIL ${label}: tls_health=${code}"
    return 1
}

log "h3spec_run start host=${VEIL_HOST} udp_port=${VEIL_HTTP3_PORT} strict=${H3SPEC_STRICT} required=${H3SPEC_REQUIRED}"

if ! command -v h3spec >/dev/null 2>&1; then
    if [[ "${H3SPEC_REQUIRED}" == "1" ]]; then
        log "FAIL h3spec: binary not installed (H3SPEC_REQUIRED=1)"
        exit 1
    fi
    log "SKIP h3spec: binary not installed (set H3SPEC_REQUIRED=1 to gate; see F-94 Dockerfile)"
    # 集計（lib/report.sh）が見る判定の行
    log "h3spec: skipped (binary not installed)"
    exit 0
fi

fails=0

# kazu-yamamoto/h3spec: 引数は `<host> <port>`（URL 形式ではない）
# 追加オプション: -n（証明書検証スキップ）、-t タイムアウト(ms)
set +e
timeout "${H3SPEC_TIMEOUT}" h3spec \
    -n \
    -t "${H3SPEC_CASE_TIMEOUT_MS}" \
    "${VEIL_HOST}" "${VEIL_HTTP3_PORT}" \
    >>"${RESULTS}" 2>&1
rc=$?
set -e

if [[ "${rc}" -eq 124 ]]; then
    log "WARN h3spec: timeout after ${H3SPEC_TIMEOUT}s"
    if [[ "${H3SPEC_STRICT}" == "1" ]]; then
        log "FAIL h3spec: timed out before the last example (strict)"
        fails=$((fails + 1))
    fi
else
    # h3spec は 1 件でも失敗すると 0 以外で終わる。既知の失敗（B-100）があるので、終了コードではなく
    # 失敗したケースと件数を一覧と照らして決める（以前は 0 以外を丸ごと失敗にするしかなく、strict を使えなかった）
    if [[ "${rc}" -eq 0 ]]; then
        log "PASS h3spec: exit=0"
    else
        log "WARN h3spec: exit=${rc} (see h3spec_report.txt)"
    fi
    verdict_rc=0
    verdict="$(h3spec_verdict "${RESULTS}" "${H3SPEC_KNOWN_FAILURES}")" || verdict_rc=$?
    while IFS= read -r line; do
        [[ -z "${line}" ]] && continue
        case "${line}" in
            UNEXPECTED*)
                if [[ "${H3SPEC_STRICT}" == "1" ]]; then
                    log "FAIL h3spec: ${line#UNEXPECTED } (strict)"
                else
                    log "WARN h3spec: ${line#UNEXPECTED }"
                fi
                ;;
            NOTE*) log "WARN h3spec: ${line#NOTE }" ;;
        esac
    done <<<"${verdict}"
    if [[ "${verdict_rc}" -ne 0 && "${H3SPEC_STRICT}" == "1" ]]; then
        fails=$((fails + 1))
    elif [[ "${verdict_rc}" -eq 0 ]]; then
        log "PASS h3spec: every failure is a known one and all examples ran"
    fi
fi

if ! check_tls_health "post_h3spec"; then
    fails=$((fails + 1))
fi

if [[ "${fails}" -eq 0 ]]; then
    log "h3spec: ok"
    exit 0
fi
log "h3spec: FAILURES (fails=${fails})"
exit 1
