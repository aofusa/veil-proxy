#!/usr/bin/env bash
# SBOM（ソフトウェア部品表）生成。将来のゼロデイ脆弱性の影響調査を迅速化する。
# syft でソースツリー（Cargo.lock）とコンテナイメージの双方から CycloneDX / SPDX を出力。
# docker のみで完結（anchore/syft イメージ）。
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../../.." && pwd)"
RESULTS_DIR="${RESULTS_DIR:-${REPO_ROOT}/tools/container_security/results}"
SYFT_IMAGE="${SYFT_IMAGE:-anchore/syft:latest}"
VEIL_IMAGE="${VEIL_IMAGE:-veil:glibc}"
REPORT="${RESULTS_DIR}/sbom_report.txt"

mkdir -p "${RESULTS_DIR}"

if [[ "${SKIP_SBOM:-0}" == "1" ]]; then
    echo "sbom: skipped (SKIP_SBOM=1)" | tee "${REPORT}"
    exit 0
fi

echo "sbom start image=${VEIL_IMAGE}" | tee "${REPORT}"

# 1) ソースツリー（Cargo.lock）から CycloneDX JSON。スキーマの版は固定する（syft の既定の 1.7 は、scan-action の
#    grype 0.97 が「sbom format not recognized」で読めない）
docker run --rm \
    -v "${REPO_ROOT}:/src:ro" \
    -v "${RESULTS_DIR}:/results:rw" \
    "${SYFT_IMAGE}" \
    scan dir:/src --source-name veil-src \
    --exclude './target/**' --exclude './fuzz/target/**' --exclude './.git/**' \
    -o cyclonedx-json@1.6=/results/sbom_source.cdx.json 2>&1 | tee -a "${REPORT}" || true

# 2) コンテナイメージ（docker デーモン経由）から SPDX JSON
docker run --rm \
    -v /var/run/docker.sock:/var/run/docker.sock:ro \
    -v "${RESULTS_DIR}:/results:rw" \
    "${SYFT_IMAGE}" \
    scan "docker:${VEIL_IMAGE}" --source-name "${VEIL_IMAGE}" \
    -o spdx-json=/results/sbom_image.spdx.json 2>&1 | tee -a "${REPORT}" || true

# 集計（lib/report.sh）が見る判定の行。以前は SBOM を作れなくても「sbom: ok」を書いていた
missing=""
for f in sbom_source.cdx.json sbom_image.spdx.json; do
    if [[ -s "${RESULTS_DIR}/${f}" ]]; then
        echo "sbom generated: ${f}" | tee -a "${REPORT}"
    else
        missing="${missing} ${f}"
    fi
done
if [[ -n "${missing}" ]]; then
    echo "sbom: FAIL (not generated:${missing})" | tee -a "${REPORT}"
else
    echo "sbom: ok" | tee -a "${REPORT}"
fi
