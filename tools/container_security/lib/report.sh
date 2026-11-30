#!/usr/bin/env bash
# container_security レポート集約（JSON + JUnit サマリ）
set -euo pipefail

# 集計するフェーズ: "<名前>:<レポート>[:<判定の名前>]"。
# 判定の名前は、台本が判定の行（「<判定の名前>: ok|failed|skipped …」）の先頭に書く名前（省略はフェーズの名前）
REPORT_PHASES=(
    "fuzz:fuzz_report.txt"
    "libfuzzer:libfuzzer_report.txt"
    "libfuzzer_asan:libfuzzer_asan_report.txt"
    "libfuzzer_tsan:libfuzzer_tsan_report.txt"
    "h2spec:h2spec_report.txt"
    "h3spec:h3spec_report.txt"
    "chaos:chaos_report.txt"
    "toxiproxy:toxiproxy_chaos_report.txt:toxiproxy_chaos"
    "circuit_breaker:circuit_breaker_chaos_report.txt:circuit_breaker_chaos"
    "slowloris:slowloris_chaos_report.txt:slowloris_chaos"
    "bad_backend:bad_backend_report.txt"
    "pumba:pumba_chaos_report.txt"
    "resource_exhaustion:resource_exhaustion_report.txt"
    "syscall_chaos:syscall_chaos_report.txt"
    "e2e_sanitizer:e2e_sanitizer_report.txt"
    "security:security_scan_report.txt:security_scan"
    "testssl:testssl_report.txt"
    "semgrep:semgrep_report.txt"
    "sbom:sbom_report.txt"
    "zap:zap_report.txt"
    "gitleaks:gitleaks_report.txt"
    "smuggling:smuggling_report.txt"
    "differential:differential_report.txt"
    "full_features_security:full_features_security_report.txt"
    "admin_security:admin_security_report.txt"
    "compression_cache:compression_cache_report.txt"
    "http3:http3_report.txt"
    "l4_flood:l4_flood_report.txt"
    "h3_flood:h3_flood_report.txt"
    "websocket:websocket_report.txt"
    "grpc:grpc_report.txt"
    "rate_limit:rate_limit_report.txt"
    "wasm_security:wasm_security_report.txt"
    "metrics_probe:metrics_probe_report.txt"
    "otel_probe:otel_probe_report.txt"
    "cargo_audit:cargo_audit_report.txt"
    "cargo_deny:cargo_deny_report.txt"
    "trivy:trivy_report.txt"
    "kernel:kernel_capabilities.txt"
)

# レポート 1 つの判定と理由を「<判定> <理由>」で標準出力に書く。判定は passed・failed・skipped。
#
# 決まり: 各フェーズの台本は、レポートに判定の行「<判定の名前>: ok|FAIL|skipped (…)」を書く（飛ばしたときも書く）。
# 集計はその行だけで決める。本文のどこかの「: ok」や skip の語では決めない（結果によらず ok を書く台本や、
# 道具の出力・veil のログの語で、失敗が passed・skipped に化けていた）。
#
# 1. レポートが無い → failed（走るはずのフェーズが何も書かずに終わった。飛ばしたフェーズは skipped の行を書く）
# 2. 行頭の「FAIL <項目>」か、判定の行の FAIL・FAILURES・failed → failed（B-158: 小さな検査の FAIL を、別の行の ok で
#    打ち消さない）
# 3. 判定の行の ok → passed（「ok (WARN: …)」は、赤にしない指摘の件数を添えた ok）
# 4. 判定の行の skipped → skipped
# 5. 判定の行が無い → failed（途中で終わった）
#
# JSON と JUnit は必ずこの 1 つの判定から書く（別々に判定すると食い違う）
phase_verdict() { # phase_verdict <判定の名前> <レポートのパス>
    local verdict="$1" path="$2"
    if [[ ! -f "${path}" ]]; then
        echo "failed report missing"
    elif grep -qE "^FAIL([[:space:]]|\$)|^${verdict}: (FAIL|FAILURES|failed)([[:space:]]|\$)" "${path}" 2>/dev/null; then
        echo "failed phase failed"
    elif grep -qE "^${verdict}: ok([[:space:]]|\$)" "${path}" 2>/dev/null; then
        echo "passed -"
    elif grep -qE "^${verdict}: skipped([[:space:]]|\$)" "${path}" 2>/dev/null; then
        echo "skipped -"
    else
        echo "failed no verdict line"
    fi
}

# 判定だけを書く（passed・failed・skipped）
phase_status() { # phase_status <判定の名前> <レポートのパス>
    local v
    v="$(phase_verdict "$1" "$2")"
    echo "${v%% *}"
}

# suite_summary.json から failed のフェーズの名前を空白区切りで書く（run.sh の終了コードはこれで決まる）
report_failed_phases() { # report_failed_phases <suite_summary.json>
    sed -n 's/.*"name": "\([^"]*\)".*"status": "failed".*/\1/p' "$1" | tr '\n' ' '
}

aggregate_reports() {
    local json_out="${RESULTS_DIR}/suite_summary.json"
    local junit_out="${RESULTS_DIR}/suite_summary_junit.xml"
    local ts
    ts="$(date -u +%Y-%m-%dT%H:%M:%SZ)"

    # 判定はフェーズごとに 1 回だけ決め、JSON と JUnit を同じ配列から書く
    local -a names=() files=() statuses=() reasons=()
    local passed=0 failed=0 skipped=0
    local entry name rest file verdict result status
    for entry in "${REPORT_PHASES[@]}"; do
        name="${entry%%:*}"
        rest="${entry#*:}"
        file="${rest%%:*}"
        verdict="${name}"
        [[ "${rest}" == *:* ]] && verdict="${rest#*:}"
        result="$(phase_verdict "${verdict}" "${RESULTS_DIR}/${file}")"
        status="${result%% *}"
        case "${status}" in
            passed) passed=$((passed + 1)) ;;
            failed) failed=$((failed + 1)) ;;
            *) skipped=$((skipped + 1)) ;;
        esac
        names+=("${name}")
        files+=("${file}")
        statuses+=("${status}")
        reasons+=("${result#* }")
    done

    local i
    {
        printf '{\n  "generated_at": "%s",\n  "phases": [\n' "${ts}"
        for ((i = 0; i < ${#names[@]}; i++)); do
            [[ "${i}" -eq 0 ]] || printf ',\n'
            printf '    {"name": "%s", "report": "%s", "status": "%s"' "${names[$i]}" "${files[$i]}" "${statuses[$i]}"
            [[ "${statuses[$i]}" == failed ]] && printf ', "reason": "%s"' "${reasons[$i]}"
            printf '}'
        done
        printf '\n  ],\n  "summary": {"passed": %d, "failed": %d, "skipped": %d}\n}\n' \
            "${passed}" "${failed}" "${skipped}"
    } >"${json_out}"

    {
        printf '%s\n' '<?xml version="1.0" encoding="UTF-8"?>'
        printf '<testsuite name="container_security" tests="%d" failures="%d" skipped="%d" timestamp="%s">\n' \
            "${#names[@]}" "${failed}" "${skipped}" "${ts}"
        for ((i = 0; i < ${#names[@]}; i++)); do
            case "${statuses[$i]}" in
                passed) printf '  <testcase classname="container_security" name="%s"/>\n' "${names[$i]}" ;;
                failed) printf '  <testcase classname="container_security" name="%s"><failure message="%s"/></testcase>\n' "${names[$i]}" "${reasons[$i]}" ;;
                *) printf '  <testcase classname="container_security" name="%s"><skipped/></testcase>\n' "${names[$i]}" ;;
            esac
        done
        printf '%s\n' '</testsuite>'
    } >"${junit_out}"

    log "レポート集約: ${json_out} ${junit_out}"
}
