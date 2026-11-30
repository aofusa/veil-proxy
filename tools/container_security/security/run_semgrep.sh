#!/usr/bin/env bash
# semgrep による SAST（自作コード＝特に src/runtime/・unsafe 周辺の静的解析）
# cargo-audit は依存関係のみを見るため、コードレベルの脆弱パターンを補完する。
# docker のみで完結（semgrep/semgrep イメージ、Rust ルールセット + カスタムルール）。
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../../.." && pwd)"
RESULTS_DIR="${RESULTS_DIR:-${REPO_ROOT}/tools/container_security/results}"
SEMGREP_IMAGE="${SEMGREP_IMAGE:-semgrep/semgrep:latest}"
# p/rust: コミュニティ Rust ルール。p/security-audit: 一般的な危険パターン。
SEMGREP_CONFIG="${SEMGREP_CONFIG:-p/rust p/security-audit}"
REPORT="${RESULTS_DIR}/semgrep_report.txt"
SARIF="${RESULTS_DIR}/semgrep.sarif"

mkdir -p "${RESULTS_DIR}"

if [[ "${SKIP_SEMGREP:-0}" == "1" ]]; then
    echo "semgrep: skipped (SKIP_SEMGREP=1)" | tee "${REPORT}"
    exit 0
fi

echo "semgrep start config=${SEMGREP_CONFIG}" | tee "${REPORT}"

# --error は付けない（findings があっても suite は継続、結果は backlog 起票用）
config_args=()
for c in ${SEMGREP_CONFIG}; do config_args+=(--config "${c}"); done
# F-64: Veil 固有のカスタムルール（.semgrep/）。io_uring/ゼロコピー/禁止事項の
# 意味のある差分だけを拾う。SEMGREP_CUSTOM_RULES=0 で無効化可能。
if [[ "${SEMGREP_CUSTOM_RULES:-1}" == "1" && -d "${REPO_ROOT}/.semgrep" ]]; then
    config_args+=(--config /repo/.semgrep)
fi

# B-243: リポジトリは /repo に置き、作業ディレクトリから `.` を走査する（/src に置くと全ファイルのパスに "src/" が
# 含まれ、ルールの paths.include "src/" が third_party・examples にも一致していた）
docker run --rm \
    -v "${REPO_ROOT}:/repo:ro" \
    -v "${RESULTS_DIR}:/results:rw" \
    -w /repo \
    "${SEMGREP_IMAGE}" \
    semgrep scan "${config_args[@]}" \
        --metrics off \
        --sarif-output=/results/semgrep.sarif \
        --exclude target --exclude fuzz/target \
        . 2>&1 | tee -a "${REPORT}" || true

# findings 件数を要約（SARIF から results 配列長を素朴に数える）
# 集計（lib/report.sh）が見る判定の行。以前は SARIF が無くても、独自の規則に検出があっても「semgrep: ok」を書いていた。
# - SARIF が無い・壊れている（道具の失敗）→ FAIL
# - .semgrep/ の独自の規則（ruleId に veil- を含む）の検出 → FAIL（veil の決まりごとの違反）
# - レジストリの規則（p/rust 等）の検出 → ok に件数を添える（unsafe の使用の一覧など。件数が増えれば行で分かる）
if [[ ! -s "${SARIF}" ]] || ! grep -q '"runs"' "${SARIF}"; then
    echo "semgrep: FAIL (no SARIF output: semgrep did not run to the end)" | tee -a "${REPORT}"
else
    # grep は 1 件も無いと 1 で終わる（pipefail で台本ごと止まり、判定の行を書けなくなる）ので、|| true で受ける
    n=$({ grep -o '"ruleId"' "${SARIF}" || true; } | wc -l | tr -d ' ')
    custom=$({ grep -oE '"ruleId": *"[^"]*veil-[^"]*"' "${SARIF}" || true; } | wc -l | tr -d ' ')
    echo "semgrep findings=${n} custom_rule_findings=${custom} (詳細: ${SARIF})" | tee -a "${REPORT}"
    if [[ "${custom}" != "0" ]]; then
        echo "semgrep: FAIL (${custom} findings of the veil rules in .semgrep/)" | tee -a "${REPORT}"
    elif [[ "${n}" != "0" ]]; then
        echo "semgrep: ok (WARN: ${n} findings of registry rules, see semgrep.sarif)" | tee -a "${REPORT}"
    else
        echo "semgrep: ok" | tee -a "${REPORT}"
    fi
fi
