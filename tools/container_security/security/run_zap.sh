#!/usr/bin/env bash
# OWASP ZAP Baseline Scan（DAST）。稼働中の Veil コンテナに対し、
# 受動スキャン + 既知のプロキシ/HTTP 脆弱性パターン（ヘッダ欠落・情報漏洩等）を検査する。
# 既存の bash ベース security_scan.sh（メソッド制限・TRACE・パストラバーサル）を補完。
# docker のみで完結（ghcr.io/zaproxy/zaproxy baseline）。
#
# 前提: run.sh から呼ばれ、Veil コンテナが ${NET_NAME} 上で稼働していること。
# 単体実行時は VEIL_TARGET_URL を明示指定する。
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../../.." && pwd)"
RESULTS_DIR="${RESULTS_DIR:-${REPO_ROOT}/tools/container_security/results}"
ZAP_IMAGE="${ZAP_IMAGE:-ghcr.io/zaproxy/zaproxy:stable}"
NET_NAME="${NET_NAME:-veil-sec-test-net}"
VEIL_CONTAINER="${VEIL_CONTAINER:-veil-sec-proxy}"
REPORT="${RESULTS_DIR}/zap_report.txt"

mkdir -p "${RESULTS_DIR}"

if [[ "${SKIP_ZAP:-0}" == "1" ]]; then
    echo "zap: skipped (SKIP_ZAP=1)" | tee "${REPORT}"
    exit 0
fi

# ターゲット URL の解決（コンテナ IP → https://<ip>:443/）
target="${VEIL_TARGET_URL:-}"
if [[ -z "${target}" ]]; then
    ip=$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' \
        "${VEIL_CONTAINER}" 2>/dev/null || true)
    # 有効にしたのに走れないときは失敗にする（飛ばした扱いにしない）
    [[ -n "${ip}" ]] || { echo "zap: FAIL (cannot run: the veil container is not running and VEIL_TARGET_URL is not set)" | tee "${REPORT}"; exit 0; }
    target="https://${ip}:443/"
fi

echo "zap baseline start target=${target}" | tee "${REPORT}"

# baseline: 受動スキャンのみ（-I: 警告があっても exit 0 で継続、backlog 起票用）
# 自己署名証明書のため TLS 検証は ZAP の既定挙動に委ねる。
# レポートの出力先: ZAP はコンテナの中の zap（uid 1000）で動くので、ホストの利用者の results/ へは書けず、
# 「AccessDeniedException /zap/wrk/zap_baseline_report.html」で html・xml が作られていなかった。誰でも書ける
# 作業ディレクトリを渡し、終わったら results/ へ写す
ZAP_WRK="${RESULTS_DIR}/zap-wrk"
rm -rf "${ZAP_WRK}"
mkdir -p "${ZAP_WRK}"
chmod 777 "${ZAP_WRK}"

# -I（警告で失敗にしない）は付けず、終了コードで見分ける: 0 = 指摘なし、2 = WARN だけ、1 = FAIL あり、それ以外 = 道具の失敗
set +e
docker run --rm \
    --network "${NET_NAME}" \
    -v "${ZAP_WRK}:/zap/wrk:rw" \
    "${ZAP_IMAGE}" \
    zap-baseline.py -t "${target}" \
        -r zap_baseline_report.html \
        -x zap_baseline_report.xml \
        2>&1 | tee -a "${REPORT}"
rc="${PIPESTATUS[0]}"
set -e
cp "${ZAP_WRK}"/zap_baseline_report.* "${RESULTS_DIR}/" 2>/dev/null || true
rm -rf "${ZAP_WRK}"

warn_new="$(sed -n 's/.*WARN-NEW: \([0-9][0-9]*\).*/\1/p' "${REPORT}" | tail -1)"
fail_new="$(sed -n 's/.*FAIL-NEW: \([0-9][0-9]*\).*/\1/p' "${REPORT}" | tail -1)"
# 集計（lib/report.sh）が見る判定の行。以前は結果によらず「zap: ok」を書いていた
if [[ ! -s "${RESULTS_DIR}/zap_baseline_report.xml" ]]; then
    echo "zap: FAIL (the report was not generated; rc=${rc})" | tee -a "${REPORT}"
elif [[ "${rc}" == "0" ]]; then
    echo "zap: ok" | tee -a "${REPORT}"
elif [[ "${rc}" == "2" ]]; then
    echo "zap: ok (WARN: ${warn_new:-?} WARN-NEW alerts, see zap_baseline_report.html)" | tee -a "${REPORT}"
elif [[ "${rc}" == "1" ]]; then
    echo "zap: FAIL (${fail_new:-?} FAIL-NEW alerts, see zap_baseline_report.html)" | tee -a "${REPORT}"
else
    echo "zap: FAIL (zap-baseline.py failed; rc=${rc})" | tee -a "${REPORT}"
fi
