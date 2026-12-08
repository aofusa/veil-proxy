#!/usr/bin/env bash
# F-86: OS/Syscall レイヤーのフォールトインジェクション（container_security レビュー提案3）
#
# Toxiproxy/Pumba はネットワーク層の障害注入だが、io_uring 自体のシステムコールレベルの
# エラーハンドリングはテストできていない。strace の syscall フォールトインジェクション
# （`-e inject=io_uring_enter:error=EBUSY` 等）で、カーネルの io_uring_enter(2) に人為的な
# エラー（EBUSY/ENOMEM/EFAULT/EINTR）を注入しつつ HTTP 負荷を与え、Veil が
# 「panic/abort/segfault せず、注入停止後にヘルスが回復する」ことを検証する。
#
# strace の ptrace には CAP_SYS_PTRACE が必要なため、suite 本体コンテナとは分離した専用
# コンテナ（--cap-add SYS_PTRACE、seccomp unconfined）を立てる（既定 SKIP）。docker のみ。
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../../.." && pwd)"
RESULTS_DIR="${RESULTS_DIR:-${REPO_ROOT}/tools/container_security/results}"
DOCKER_DIR="${REPO_ROOT}/docker"
NET_NAME="${NET_NAME:-veil-sec-test-net}"
VEIL_IMAGE="${VEIL_IMAGE:-veil:glibc}"
SC_CONTAINER="${SC_CONTAINER:-veil-sec-syscall}"
# 注入対象の syscall とエラーコード（空白区切り。io_uring_enter の submit/complete 経路に効く EBUSY/ENOMEM/EINTR を
# 順に試す）。io_uring_setup は既定に入れない: strace は veil が応答してから attach するので、リングを作る
# io_uring_setup は attach の後に一度も呼ばれず、注入は 0 回だった（何も試験していなかった）。
SC_INJECTIONS="${SC_INJECTIONS:-io_uring_enter:error=EBUSY io_uring_enter:error=ENOMEM io_uring_enter:error=EINTR}"
# 注入開始オフセット（when=<first>+<step>）。B-242: strace は veil が要求に応答してから `-p 1` で attach する
# （起動時から strace で包むと、起動の I/O がオフセットを使い切って運転中の注入を試験できなかった）。
# attach 後の回数なので既定は 1 回目から。
SC_WHEN_FIRST="${SC_WHEN_FIRST:-1}"
# 注入間隔（<step> 回に 1 回）。1 に近いほど厳しい。既定は 5 回に 1 回。
SC_WHEN_STEP="${SC_WHEN_STEP:-5}"
SC_LOAD_SECONDS="${SC_LOAD_SECONDS:-15}"
REPORT="${RESULTS_DIR}/syscall_chaos_report.txt"

mkdir -p "${RESULTS_DIR}"

if [[ "${SKIP_SYSCALL_CHAOS:-1}" == "1" ]]; then
    echo "syscall_chaos: skipped (SKIP_SYSCALL_CHAOS=1)" | tee "${REPORT}"
    exit 0
fi

cleanup_sc() { docker rm -f "${SC_CONTAINER}" >/dev/null 2>&1 || true; }
trap cleanup_sc EXIT

# 有効にしたのに走れないときは失敗にする（以前は「スキップ」と書いて 0 で終わり、集計の外で見えなかった）。
# 集計（lib/report.sh）は「syscall_chaos: FAIL」の行で failed にする
cannot_run() {
    echo "syscall_chaos: FAIL (cannot run: $1)" | tee -a "${REPORT}"
    [[ "${SYSCALL_CHAOS_BLOCKING:-0}" == "1" ]] && exit 1
    exit 0
}

: >"${REPORT}"
echo "syscall_chaos start when=${SC_WHEN_FIRST}+${SC_WHEN_STEP} load=${SC_LOAD_SECONDS}s" | tee -a "${REPORT}"

docker network inspect "${NET_NAME}" >/dev/null 2>&1 || docker network create "${NET_NAME}" >/dev/null

# strace 入りの実行イメージを用意（Veil バイナリを debian:bookworm-slim + strace 上で動かす）。
# Veil イメージは distroless 相当で strace を含まないため、バイナリを取り出して同梱する。
SC_RUN_IMAGE="veil-sec-strace:local"
build_strace_image() {
    echo "== strace 実行イメージをビルド ==" | tee -a "${REPORT}"
    # ビルドコンテキストは results 配下（リポジトリツリー内）に置く。docker デーモンが
    # ホストの /tmp を参照できない環境（rootless 等）でも build できるようにするため。
    local ctx
    ctx="${RESULTS_DIR}/syscall-strace-ctx"
    rm -rf "${ctx}"
    mkdir -p "${ctx}"
    # Veil バイナリを取り出す（docker cp は環境により無音失敗するため export | tar で抽出）。
    local cid
    cid=$(docker create "${VEIL_IMAGE}")
    if ! docker export "${cid}" | tar -x -C "${ctx}" veil usr/local/bin/veil 2>/dev/null; then
        docker export "${cid}" | tar -x -C "${ctx}" veil 2>/dev/null || true
    fi
    docker rm -f "${cid}" >/dev/null 2>&1 || true
    if [[ ! -f "${ctx}/veil" && -f "${ctx}/usr/local/bin/veil" ]]; then
        mv "${ctx}/usr/local/bin/veil" "${ctx}/veil"
    fi
    if [[ ! -f "${ctx}/veil" ]]; then
        rm -rf "${ctx}"
        cannot_run "the veil binary could not be extracted from ${VEIL_IMAGE}"
    fi
    cat >"${ctx}/Dockerfile" <<'DOCKERFILE'
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends strace ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && (id nonroot >/dev/null 2>&1 || useradd -r -U -M -s /usr/sbin/nologin nonroot)
COPY veil /usr/local/bin/veil
RUN chmod +x /usr/local/bin/veil
ENTRYPOINT ["/usr/local/bin/veil"]
DOCKERFILE
    timeout --kill-after=30 "${DOCKER_BUILD_TIMEOUT_SEC:-1800}" docker build -q -t "${SC_RUN_IMAGE}" "${ctx}" >>"${REPORT}" 2>&1 \
        || cannot_run "the strace image could not be built"
    rm -rf "${ctx}"
}
build_strace_image

# 単一の注入設定で 1 回検証する。
# 出力: "<injection> runtime=<ok|panic|exited|…> recovered=<yes|no|n/a> injected=<N|?>"
# （recovered=n/a は回復を確かめる前に止まった。injected は strace が実際に注入した回数で、? は数えられなかった）
run_one_injection() {
    local inject="$1"
    cleanup_sc
    local when="when=${SC_WHEN_FIRST}+${SC_WHEN_STEP}"

    # Veil を普通に起動し（PID 1）、要求に応答してから strace を attach して io_uring_enter 等に人為エラーを注入する。
    # -f: 全スレッドに attach（thread-per-core）。エラー注入対象以外はそのまま通す。
    if ! docker run -d --name "${SC_CONTAINER}" --network "${NET_NAME}" \
        --cap-add SYS_PTRACE --security-opt seccomp=unconfined \
        --tmpfs /var/cache/veil:rw,nosuid,uid=0,gid=0,size=64m \
        --tmpfs /var/tmp/veil:rw,nosuid,uid=0,gid=0,size=32m \
        -v "${DOCKER_DIR}/assets/conf.d/config.toml:/etc/veil/conf.d/config.toml:ro" \
        -v "${DOCKER_DIR}/assets/ssl:/etc/veil/ssl:ro" \
        -v "${DOCKER_DIR}/assets/www:/var/www:ro" \
        --entrypoint /usr/local/bin/veil \
        "${SC_RUN_IMAGE}" \
        -c /etc/veil/conf.d/config.toml \
        >/dev/null 2>>"${REPORT}"; then
        echo "${inject} runtime=start-error recovered=n/a injected=0"
        return
    fi

    local ip
    ip=$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "${SC_CONTAINER}" 2>/dev/null || true)
    local ready=no r
    for r in $(seq 1 20); do
        if [[ -n "${ip}" ]] && docker run --rm --network "${NET_NAME}" curlimages/curl:latest \
            curl -sk --max-time 2 -o /dev/null -w '%{http_code}' "https://${ip}:443/" 2>/dev/null \
            | grep -qE '^[1-5][0-9]{2}$'; then
            ready=yes; break
        fi
        sleep 1
    done
    if [[ "${ready}" != yes ]]; then
        echo "${inject} runtime=start-error recovered=n/a injected=0"
        return
    fi
    # 注入を始める（attach 後の syscall から数える）。strace の出力はコンテナの中に残し、後で注入の回数を数える
    # （以前は -o /dev/null で、注入が一度も起きなくても分からなかった）。trace は注入する syscall だけに絞る
    # （全部の syscall を書くと出力が大きくなる）
    local syscall="${inject%%:*}"
    if ! docker exec -d "${SC_CONTAINER}" strace -f -p 1 -o /tmp/strace.out \
        -e "trace=${syscall}" -e "inject=${inject}:${when}" 2>>"${REPORT}"; then
        echo "${inject} runtime=attach-error recovered=n/a injected=0"
        return
    fi
    sleep 2

    # --- 注入中の負荷（curl 連打。strace 下で低速のため軽め）---
    if [[ -n "${ip}" ]]; then
        docker run --rm --network "${NET_NAME}" curlimages/curl:latest \
            sh -c "for i in \$(seq 1 40); do curl -sk --max-time 3 https://${ip}:443/ >/dev/null 2>&1 || true; done" \
            >>"${REPORT}" 2>&1 || true
    fi

    # panic / abort / segfault の検査。exit code 0 の終了は graceful（fault で進行不能なら
    # 安全にシャットダウンするのが正しい挙動。panic/segfault/hang でないことが合格条件）。
    local runtime status exitcode
    status=$(docker inspect -f '{{.State.Status}}' "${SC_CONTAINER}" 2>/dev/null || echo absent)
    exitcode=$(docker inspect -f '{{.State.ExitCode}}' "${SC_CONTAINER}" 2>/dev/null || echo "?")
    if docker logs "${SC_CONTAINER}" 2>&1 | grep -qiE 'panic|RUST_BACKTRACE|segfault|SIGSEGV|SIGABRT'; then
        runtime="panic"
    elif [[ "${status}" == "running" ]]; then
        runtime="ok"
    elif [[ "${exitcode}" == "0" ]]; then
        runtime="graceful-exit"
    else
        runtime="exited(${exitcode})"
    fi

    # --- 回復フェーズ: 注入は when=1+step のため一定確率で通し続けるが、負荷停止後に
    #     プロセスが生存していればヘルスが応答するはず。数回リトライで判定する。---
    local recovered="no"
    if [[ "${runtime}" == "ok" && -n "${ip}" ]]; then
        local r
        for r in 1 2 3 4 5; do
            if docker run --rm --network "${NET_NAME}" curlimages/curl:latest \
                curl -sk --max-time 5 -o /dev/null -w '%{http_code}' "https://${ip}:443/" 2>/dev/null \
                | grep -qE '^[0-9]{3}$'; then
                recovered="yes"; break
            fi
            sleep 1
        done
    else
        recovered="n/a"
    fi

    # strace が実際に注入した回数（出力の「(INJECTED)」の行）。コンテナが止まっていると読めない
    local injected
    injected="$(docker exec "${SC_CONTAINER}" sh -c 'grep -c "(INJECTED)" /tmp/strace.out 2>/dev/null' 2>/dev/null || true)"
    [[ "${injected}" =~ ^[0-9]+$ ]] || injected="?"

    if [[ "${runtime}" == graceful-exit || "${runtime}" == exited* ]]; then
        {
            echo "  --- ${inject} container exited; last logs ---"
            docker logs --tail 8 "${SC_CONTAINER}" 2>&1 | sed 's/^/  | /'
        } >>"${REPORT}"
    fi
    echo "${inject} runtime=${runtime} recovered=${recovered} injected=${injected}"
}

echo "== io_uring syscall フォールトインジェクション ==" | tee -a "${REPORT}"
fail=0
for inject in ${SC_INJECTIONS}; do
    line="$(run_one_injection "${inject}")"
    echo "  ${line}" | tee -a "${REPORT}"
    # panic は安全性違反 = findings。B-242: 一時的なエラーで止まる（exited）のも findings にする
    # （以前は graceful な終了として数えず、起動の失敗が ok に集計されていた）
    if echo "${line}" | grep -qE 'runtime=(panic|exited|graceful-exit|start-error|attach-error)'; then
        echo "  WARNING: ${inject} で ${line#* } を検出（backlog 起票対象）" | tee -a "${REPORT}"
        docker logs "${SC_CONTAINER}" 2>&1 | grep -iE 'panic|abort|segfault' | head -5 | tee -a "${REPORT}" || true
        fail=$((fail + 1))
    elif echo "${line}" | grep -q 'recovered=no'; then
        # 動いてはいるが、注入の後に応答しなくなった（ハング）
        echo "  WARNING: ${inject} の後に応答が戻らない（backlog 起票対象）" | tee -a "${REPORT}"
        fail=$((fail + 1))
    elif [[ "${inject%%:*}" == io_uring_enter ]] && echo "${line}" | grep -q 'injected=0$'; then
        # io_uring_enter は運転中に必ず呼ばれる。注入が 0 回なら、試験したつもりで何もしていない
        echo "  WARNING: ${inject} は一度も注入されなかった（strace の attach・書式を確認）" | tee -a "${REPORT}"
        fail=$((fail + 1))
    elif echo "${line}" | grep -q 'injected=0$'; then
        echo "  NOTE: ${inject} は attach の後に一度も呼ばれなかった（注入は起きていない）" | tee -a "${REPORT}"
    fi
done

echo "syscall_chaos: done (findings=${fail}; SQ 満杯ハングは B-24 で修正済み)" | tee -a "${REPORT}"
# 集計（lib/report.sh）が見る判定の行（resource_exhaustion と同じ形。以前は「done」の行だけで、どの印にも
# 当たらず集計に入っていなかった）
if [[ "${fail}" != "0" ]]; then
    echo "syscall_chaos: FAIL (findings=${fail})" | tee -a "${REPORT}"
else
    echo "syscall_chaos: ok (findings=0)" | tee -a "${REPORT}"
fi
if [[ "${SYSCALL_CHAOS_BLOCKING:-0}" == "1" && "${fail}" != "0" ]]; then
    exit 1
fi
