#!/usr/bin/env bash
# F-85: E2E カオステストへの ASAN/TSAN 統合（container_security レビュー提案2）
#
# Sanitizer は従来 libFuzzer（プロトコルパーサー）にのみ適用され、プロキシ全体を通した
# メモリアクセス違反・データ競合（io_uring 固有の Future Drop 時 UAF 等）を実行レベルで
# 検出できていなかった。本フェーズは **sanitizer ビルドの Veil バイナリ** をコンテナで起動し、
# 高並行 HTTP/HTTPS 負荷・接続チャーン・SIGHUP リロードをかけ、コンテナログの sanitizer
# レポート（`ERROR: AddressSanitizer` / `WARNING: ThreadSanitizer`）を検査する。
#
# ASAN/TSAN ビルドは nightly + `-Zbuild-std` を要し重いため既定 SKIP。docker のみで完結。
# F-279: 終了は負荷を流したまま TERM を送る（graceful shutdown 中の処理中の要求。SAN_TERM_UNDER_LOAD=0 で従来どおり
# 負荷の後）。TSAN は veil-alloc を足して回す（SAN_TSAN_VEIL_ALLOC=0 で外す）。
# 有効化: `RUN_E2E_ASAN=1`（address）または `RUN_E2E_TSAN=1`（thread）。
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../../.." && pwd)"
RESULTS_DIR="${RESULTS_DIR:-${REPO_ROOT}/tools/container_security/results}"
DOCKER_DIR="${REPO_ROOT}/docker"
NET_NAME="${NET_NAME:-veil-sec-test-net}"
RUST_IMAGE="${RUST_FUZZ_IMAGE:-rustlang/rust:nightly-bookworm}"
SAN_CONTAINER="${SAN_CONTAINER:-veil-sec-san}"
SAN_RUN_IMAGE="veil-sec-san:local"
# sanitizer ビルドの feature（`--no-default-features` で指定）。
# 重要: mimalloc（default features）は ASAN/TSAN の独自アロケータと競合するため **必ず外す**。
# 既定は io_uring データプレーン（TCP/TLS/HTTP1/2/L4 splice/cache/buffering）を網羅しつつ、
# build-std 下で極端に重い C 依存（http3=quiche/boringssl・wasm=wasmtime）を除いた代表セット。
# 網羅性を上げたい場合は full 相当（mimalloc 抜き）を明示指定する:
#   SAN_CARGO_FEATURES="ktls,http2,http3,grpc-full,wasm,opentelemetry,compression,cache,metrics,websocket,rate-limit,buffering,admin,access-log,l4-proxy"
SAN_CARGO_FEATURES="${SAN_CARGO_FEATURES:-ktls,http2,cache,buffering,compression,metrics,websocket,rate-limit,access-log,l4-proxy}"
SAN_LOAD_SECONDS="${SAN_LOAD_SECONDS:-20}"
SAN_TARGET="${SAN_TARGET:-x86_64-unknown-linux-gnu}"
REPORT="${E2E_SANITIZER_REPORT:-${RESULTS_DIR}/e2e_sanitizer_report.txt}"

mkdir -p "${RESULTS_DIR}"

# sanitizer 選択（address が既定。RUN_E2E_TSAN=1 で thread）。
RUN_E2E_ASAN="${RUN_E2E_ASAN:-0}"
RUN_E2E_TSAN="${RUN_E2E_TSAN:-0}"
if [[ "${RUN_E2E_ASAN}" != "1" && "${RUN_E2E_TSAN}" != "1" ]]; then
    echo "e2e_sanitizer: skipped (RUN_E2E_ASAN=0 かつ RUN_E2E_TSAN=0)" | tee "${REPORT}"
    exit 0
fi
if [[ "${RUN_E2E_ASAN}" == "1" && "${RUN_E2E_TSAN}" == "1" ]]; then
    # B-241: 両方が有効なら address → thread の順に別々に回す（以前は thread だけ走り、ASAN の E2E は一度も走っていなかった）。
    # それぞれのレポートは e2e_sanitizer_<sanitizer>_report.txt、e2e_sanitizer_report.txt には両方を続けて書く
    : >"${REPORT}"
    rc=0
    for san in address thread; do
        sub="${RESULTS_DIR}/e2e_sanitizer_${san}_report.txt"
        if [[ "${san}" == address ]]; then asan=1 tsan=0; else asan=0 tsan=1; fi
        RUN_E2E_ASAN="${asan}" RUN_E2E_TSAN="${tsan}" E2E_SANITIZER_REPORT="${sub}" bash "$0" || rc=1
        cat "${sub}" >>"${REPORT}" 2>/dev/null || echo "e2e_sanitizer: FAIL (${san} report missing)" | tee -a "${REPORT}"
    done
    exit "${rc}"
fi
# 有効にしたのに走れないときは失敗にする（以前は「スキップ」と書いて 0 で終わり、サニタイザが一度も走らないまま
# 緑になっていた）。集計（lib/report.sh）は「e2e_sanitizer: FAIL」の行で failed にする
cannot_run() {
    echo "e2e_sanitizer: FAIL (cannot run: $1)" | tee -a "${REPORT}"
    [[ "${E2E_SANITIZER_BLOCKING:-0}" == "1" ]] && exit 1
    exit 0
}
if [[ "${RUN_E2E_TSAN}" == "1" ]]; then
    SANITIZER="thread"
    SAN_ERROR_RE='ThreadSanitizer|data race|WARNING: ThreadSanitizer'
    # F-279: TSAN は veil-alloc（スレッドをまたぐ解放・リモートフリーのリスト）も計装して回す。
    # ASAN は自前のアロケータを使うと検査できないので system のまま。SAN_TSAN_VEIL_ALLOC=0 で外す
    if [[ "${SAN_TSAN_VEIL_ALLOC:-1}" == "1" && ",${SAN_CARGO_FEATURES}," != *",veil-alloc,"* ]]; then
        SAN_CARGO_FEATURES="${SAN_CARGO_FEATURES},veil-alloc"
    fi
else
    SANITIZER="address"
    SAN_ERROR_RE='ERROR: AddressSanitizer|heap-use-after-free|heap-buffer-overflow|LeakSanitizer|detected memory leaks'
fi

cleanup_san() { docker rm -f "${SAN_CONTAINER}" >/dev/null 2>&1 || true; }
trap cleanup_san EXIT

: >"${REPORT}"
echo "e2e_sanitizer start sanitizer=${SANITIZER} features=${SAN_CARGO_FEATURES} load=${SAN_LOAD_SECONDS}s" | tee -a "${REPORT}"

docker network inspect "${NET_NAME}" >/dev/null 2>&1 || docker network create "${NET_NAME}" >/dev/null

# --- ビルドフェーズ: sanitizer 有効の Veil バイナリを nightly コンテナで生成 ---
# -Zbuild-std で std ごと sanitizer 計装する（io_uring 周辺の unsafe を確実にカバー）。
SAN_BUILD_OUT="${RESULTS_DIR}/cargo-target-e2e-san"
mkdir -p "${SAN_BUILD_OUT}"
echo "== sanitizer(${SANITIZER}) Veil バイナリをビルド（重い・数分）==" | tee -a "${REPORT}"
if ! docker run --rm \
    -v "${REPO_ROOT}:/app:rw" \
    -v "${SAN_BUILD_OUT}:/target:rw" \
    -w /app \
    -e CARGO_TARGET_DIR=/target \
    -e RUSTFLAGS="-Zsanitizer=${SANITIZER}" \
    "${RUST_IMAGE}" \
    bash -c "
        set -euo pipefail
        # full features は quiche(boringssl) のビルドに cmake + C/C++ ツールチェインを要する。
        # aws-lc-sys の bindgen（B-79 で有効化）には libclang も要る（run_libfuzzer.sh と同じ）。
        export DEBIAN_FRONTEND=noninteractive
        apt-get update >/dev/null 2>&1 && \
            apt-get install -y --no-install-recommends cmake build-essential perl clang libclang-dev >/dev/null 2>&1 || true
        if [ -z \"\${LIBCLANG_PATH:-}\" ]; then
            export LIBCLANG_PATH=\$(dirname \$(ls /usr/lib/llvm-*/lib/libclang.so* 2>/dev/null | head -1))
        fi
        rustup component add rust-src 2>/dev/null || true
        # --no-default-features で mimalloc を確実に外す（ASAN の独自アロケータと競合するため）。
        cargo build -Zbuild-std --target ${SAN_TARGET} \
            --no-default-features --features '${SAN_CARGO_FEATURES}' --bin veil 2>&1 | tail -20
    " >>"${REPORT}" 2>&1; then
    cannot_run "the ${SANITIZER} sanitizer build failed (see the log above)"
fi

SAN_BIN="${SAN_BUILD_OUT}/${SAN_TARGET}/debug/veil"
if [[ ! -f "${SAN_BIN}" ]]; then
    cannot_run "the sanitizer binary is missing (${SAN_BIN})"
fi

# --- パッケージング: バイナリ + sanitizer ランタイム依存を含む実行イメージ ---
# ビルドコンテキストは results 配下（docker デーモンが /tmp 非参照の環境に対応）。
SAN_CTX="${RESULTS_DIR}/e2e-san-ctx"
rm -rf "${SAN_CTX}"; mkdir -p "${SAN_CTX}"
cp "${SAN_BIN}" "${SAN_CTX}/veil"
cat >"${SAN_CTX}/Dockerfile" <<'DOCKERFILE'
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates llvm \
    && rm -rf /var/lib/apt/lists/*
# 設定の drop_privileges（nonroot:nonroot）は distroless の UID/GID 65532 を前提にしている。
# debian-slim には無いので作る（無いと veil が起動直後に終了し、負荷が一度も当たらない）。
RUN groupadd -g 65532 nonroot && useradd -u 65532 -g nonroot -M -s /usr/sbin/nologin nonroot
COPY veil /usr/local/bin/veil
RUN chmod +x /usr/local/bin/veil
ENTRYPOINT ["/usr/local/bin/veil"]
DOCKERFILE
if ! timeout --kill-after=30 "${DOCKER_BUILD_TIMEOUT_SEC:-1800}" docker build -q -t "${SAN_RUN_IMAGE}" "${SAN_CTX}" >>"${REPORT}" 2>&1; then
    cannot_run "the run image could not be built"
fi
rm -rf "${SAN_CTX}"

# --- 起動フェーズ: seccomp/Landlock は sanitizer と干渉するため緩和して実行 ---
# ASAN ランタイムは追加の mmap/シグナル操作を行うため seccomp=unconfined とする。
# ASAN_OPTIONS: abort_on_error でクラッシュ時に確実に終了、detect_leaks はプロセス終了時。
SAN_OPTS_ENV=()
if [[ "${SANITIZER}" == "address" ]]; then
    SAN_OPTS_ENV=(-e "ASAN_OPTIONS=abort_on_error=1:detect_leaks=1:halt_on_error=0")
else
    SAN_OPTS_ENV=(-e "TSAN_OPTIONS=halt_on_error=0:second_deadlock_stack=1")
fi

# LeakSanitizer は終了時に ptrace で全スレッドを止めてから走査する。veil 自身の seccomp（ptrace を
# 許可しない）・Landlock（ドメイン内からの ptrace を拒否する）・特権降格（setuid 後は dumpable でなく
# なる）のいずれかが有効だと、LeakSanitizer が「fatal error」で落ちて検査できない（F-185。以前は終了を
# 待たずにログを見ていたので気付かなかった）。sanitizer 実行用の設定ではこの 3 つを外す。
SAN_CONFIG="${RESULTS_DIR}/e2e-san-config.toml"
sed -e 's/^enable_seccomp = true/enable_seccomp = false/' \
    -e 's/^enable_landlock = true/enable_landlock = false/' \
    -e 's/^drop_privileges_\(user\|group\) = .*/# &（sanitizer 実行では外す）/' \
    "${DOCKER_DIR}/assets/conf.d/config.toml" >"${SAN_CONFIG}"

echo "== sanitizer Veil を起動しカオス負荷 ==" | tee -a "${REPORT}"
if ! docker run -d --name "${SAN_CONTAINER}" --network "${NET_NAME}" \
    --security-opt seccomp=unconfined \
    "${SAN_OPTS_ENV[@]}" \
    --tmpfs /var/cache/veil:rw,nosuid,uid=65532,gid=65532,size=128m \
    --tmpfs /var/tmp/veil:rw,nosuid,uid=65532,gid=65532,size=64m \
    -v "${SAN_CONFIG}:/etc/veil/conf.d/config.toml:ro" \
    -v "${DOCKER_DIR}/assets/ssl:/etc/veil/ssl:ro" \
    -v "${DOCKER_DIR}/assets/www:/var/www:ro" \
    "${SAN_RUN_IMAGE}" -c /etc/veil/conf.d/config.toml \
    >/dev/null 2>>"${REPORT}"; then
    cannot_run "the ${SANITIZER} sanitizer container did not start"
fi

SAN_IP=$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "${SAN_CONTAINER}" 2>/dev/null || true)
sleep 5

# 起動時点で sanitizer エラーが出ていないか、そもそも起動できたか。
# 起動できていなければ負荷は一度も当たらないので「エラーなし」と報告してはならない。
started=1
if [[ "$(docker inspect -f '{{.State.Status}}' "${SAN_CONTAINER}" 2>/dev/null || echo absent)" != "running" ]]; then
    started=0
    echo "e2e_sanitizer: 起動直後に終了（ログ確認）" | tee -a "${REPORT}"
    docker logs --tail 30 "${SAN_CONTAINER}" 2>&1 | sed 's/^/  | /' | tee -a "${REPORT}"
fi

# --- カオス負荷: 高並行 HTTP/HTTPS + 接続チャーン + SIGHUP リロード ---
if [[ -n "${SAN_IP}" ]]; then
    # 高並行 + 短時間接続の churn（ASAN 下では低速なため wrk ではなく curl 並列で軽めに）。
    docker run --rm --network "${NET_NAME}" curlimages/curl:latest sh -c "
        end=\$(( \$(date +%s) + ${SAN_LOAD_SECONDS} ))
        while [ \$(date +%s) -lt \$end ]; do
            for i in \$(seq 1 16); do
                curl -sk --max-time 3 https://${SAN_IP}:443/ >/dev/null 2>&1 &
                curl -s  --max-time 3 http://${SAN_IP}:80/  >/dev/null 2>&1 &
            done
            wait
        done
    " >>"${REPORT}" 2>&1 || true

    # SIGHUP リロードを負荷中に数回送出（カーネル連携中の UAF/リークを誘発）。
    for _ in 1 2 3; do
        docker kill --signal=HUP "${SAN_CONTAINER}" >/dev/null 2>&1 || true
        sleep 1
    done
    # 追加の短時間接続 churn。
    docker run --rm --network "${NET_NAME}" curlimages/curl:latest sh -c "
        for i in \$(seq 1 60); do curl -sk --max-time 2 https://${SAN_IP}:443/ >/dev/null 2>&1 || true; done
    " >>"${REPORT}" 2>&1 || true
fi

# F-279（B-223・B-225）: 処理中の要求（送信中の応答・受信中の本文）を抱えたまま graceful shutdown に入る。
# 負荷を流しながら TERM を送り、終了処理と処理中のタスクの破棄が sanitizer に掛からないことを見る。
SAN_TERM_UNDER_LOAD="${SAN_TERM_UNDER_LOAD:-1}"
load_pid=""
if [[ -n "${SAN_IP}" && "${SAN_TERM_UNDER_LOAD}" == "1" ]]; then
    echo "== 負荷中に TERM（graceful shutdown 中の処理中の要求）==" | tee -a "${REPORT}"
    docker run --rm --network "${NET_NAME}" curlimages/curl:latest sh -c "
        end=\$(( \$(date +%s) + 15 ))
        while [ \$(date +%s) -lt \$end ]; do
            for i in \$(seq 1 16); do
                curl -sk --http2 --max-time 5 https://${SAN_IP}:443/ >/dev/null 2>&1 &
                curl -s  --max-time 5 -X POST --data-binary @/etc/os-release http://${SAN_IP}:80/ >/dev/null 2>&1 &
            done
            wait
        done
    " >>"${REPORT}" 2>&1 &
    load_pid=$!
    sleep 3
fi

# プロセスを正常終了させて LeakSanitizer のプロセス終了時レポートを促す。
# LeakSanitizer はプロセス終了時にだけ走るので、終了を待って終了コードまで確かめる
# （以前は TERM の 3 秒後にログを見ていた。sanitizer ビルドは graceful shutdown に時間がかかり、
# 終了前のログに LeakSanitizer の出力が無いのを「リークなし」と報告していた。F-185）。
# リークがあると LeakSanitizer は非 0 で終了する（abort_on_error=1 では abort）。
SAN_EXIT_WAIT="${SAN_EXIT_WAIT:-120}"
docker kill --signal=TERM "${SAN_CONTAINER}" >/dev/null 2>&1 || true
exited=0
exit_code=""
for _ in $(seq 1 "${SAN_EXIT_WAIT}"); do
    if [[ "$(docker inspect -f '{{.State.Status}}' "${SAN_CONTAINER}" 2>/dev/null || echo absent)" == "exited" ]]; then
        exited=1
        exit_code="$(docker inspect -f '{{.State.ExitCode}}' "${SAN_CONTAINER}" 2>/dev/null || echo '?')"
        break
    fi
    sleep 1
done
[[ -n "${load_pid}" ]] && { kill "${load_pid}" 2>/dev/null || true; wait "${load_pid}" 2>/dev/null || true; }
echo "e2e_sanitizer: TERM 後の終了 exited=${exited} exit_code=${exit_code:-none}（待機上限 ${SAN_EXIT_WAIT}s）" | tee -a "${REPORT}"

# --- 判定: コンテナログに sanitizer エラーが出ていないこと ---
LOGS="$(docker logs "${SAN_CONTAINER}" 2>&1 || true)"
echo "--- sanitizer container logs (tail) ---" >>"${REPORT}"
echo "${LOGS}" | tail -40 >>"${REPORT}"

# 集計（lib/report.sh）が見る判定の行は「e2e_sanitizer: ok (…)」「e2e_sanitizer: FAIL (…)」（以前は小文字の failed と
# 「エラーなし」で、どの印にも当たらず集計に入っていなかった）
fail=0
if [[ "${started}" != "1" ]]; then
    echo "e2e_sanitizer: FAIL (${SANITIZER}: veil が起動しなかったため未検証)" | tee -a "${REPORT}"
    fail=1
elif echo "${LOGS}" | grep -qE "${SAN_ERROR_RE}"; then
    echo "e2e_sanitizer: ${SANITIZER}Sanitizer エラーを検出（backlog 起票対象）" | tee -a "${REPORT}"
    echo "${LOGS}" | grep -E "${SAN_ERROR_RE}" | head -10 | tee -a "${REPORT}"
    echo "e2e_sanitizer: FAIL (${SANITIZER}: sanitizer errors detected)" | tee -a "${REPORT}"
    fail=1
elif [[ "${exited}" != "1" ]]; then
    echo "e2e_sanitizer: FAIL (${SANITIZER}: TERM 後 ${SAN_EXIT_WAIT}s で終了せず、終了時の検査が走っていないため未検証)" | tee -a "${REPORT}"
    fail=1
elif [[ "${exit_code}" != "0" ]]; then
    echo "e2e_sanitizer: FAIL (${SANITIZER}: 終了コード ${exit_code}。sanitizer の報告か異常終了。ログ確認)" | tee -a "${REPORT}"
    fail=1
else
    echo "e2e_sanitizer: ok (${SANITIZER}: no errors, exit_code=0; カオス負荷 + SIGHUP を通過)" | tee -a "${REPORT}"
fi

echo "e2e_sanitizer: done (findings=${fail})" | tee -a "${REPORT}"
if [[ "${E2E_SANITIZER_BLOCKING:-0}" == "1" && "${fail}" != "0" ]]; then
    exit 1
fi
