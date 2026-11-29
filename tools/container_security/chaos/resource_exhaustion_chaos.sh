#!/usr/bin/env bash
# リソース枯渇カオス: CPU・メモリ・FD・PID を極端に絞った cgroup 制約下で Veil を起動し、
# 高並行負荷をかけて「Graceful Degradation（接続拒否/エラー応答）に留まり panic/OOM-Kill/
# ハングしない」ことを検証する（F-53 拡充・レポート §2.2.2）。
#
# suite が管理する本体コンテナとは別に、専用の制約付きコンテナを立てて検証する（既定 SKIP）。
# docker のみで完結。
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../../.." && pwd)"
RESULTS_DIR="${RESULTS_DIR:-${REPO_ROOT}/tools/container_security/results}"
DOCKER_DIR="${REPO_ROOT}/docker"
NET_NAME="${NET_NAME:-veil-sec-test-net}"
VEIL_IMAGE="${VEIL_IMAGE:-veil:glibc}"
HARNESS_IMAGE="${HARNESS_IMAGE:-veil-sec-harness:local}"
SECCOMP="${DOCKER_DIR}/assets/security/seccomp.json"
RX_CONTAINER="${RX_CONTAINER:-veil-sec-rx}"
# 制約値（極端に小さく設定して枯渇を誘発）
RX_MEMORY="${RX_MEMORY:-48m}"
RX_CPUS="${RX_CPUS:-0.25}"
RX_PIDS="${RX_PIDS:-64}"
RX_NOFILE="${RX_NOFILE:-256}"
# メモリスイープ: 段階的に絞って「起動失敗」と「稼働中枯渇」の閾値を切り分ける。
# 空白区切り。既定は緩→厳。SKIP_RESOURCE_EXHAUSTION_SWEEP=1 で単発（RX_MEMORY のみ）。
RX_MEMORY_SWEEP="${RX_MEMORY_SWEEP:-128m 96m 64m 48m 32m}"
# 合否の下限（B-509）。この値より小さい段で合否に数えない（境目の記録の NOTE の行にする）のは、負荷をさばいた後（wrk の要求が
# 1 以上）のメモリの枯渇だけ: OOM kill と、cgroup の上限に当たった（memory.events の max が 1 以上）うえで負荷の後に応答しない
# こと。既定の 64m は利用者向けの目安（docs/guide/ja/performance.md の「64MB のコンテナで TLS のアイドル接続 600 本と処理中の
# 400 接続を維持できます」）で、それより小さいコンテナは `[security] max_concurrent_connections` で上限を設ける前提（試験の設定は
# 設けない）。--cpus 0.25 で回せる量はランナーの CPU で変わり（2026-11-29 は同じコミットで 2.7 倍）、32m の段の OOM kill は速い
# ランナーに当たった回だけ起きた。それ以外（panic・起動の失敗〈負荷が無いのでランナーの速さに依らない〉・それ以外の終了・メモリの
# 割り当ての失敗〈cgroup の上限は割り当ての失敗でなく OOM kill になる〉・要求を 1 件もさばかずに止まる・負荷を掛けられない・
# 負荷の後の確認を走らせられない・コンテナを作れない）は段によらず findings。単発（SKIP_RESOURCE_EXHAUSTION_SWEEP=1）の既定の
# 下限はその段（RX_MEMORY）。
RX_MEMORY_FLOOR="${RX_MEMORY_FLOOR:-}"
# 負荷の後、状態を決める前に見続ける秒数（整数。2026-11-29 の OOM kill は 20 秒の負荷を全部さばいた後に起きた）
RX_SETTLE_SECS="${RX_SETTLE_SECS:-3}"
# メモリを採る間隔（秒）と、段ごとのメモリの最大を採る cgroup v2 の場所（試験で差し替える）
RX_SAMPLE_INTERVAL="${RX_SAMPLE_INTERVAL:-0.2}"
RX_CGROUP_ROOT="${RX_CGROUP_ROOT:-/sys/fs/cgroup}"
# ログの panic・異常終了の痕跡（Rust の panic・スタックあふれ・実行時の異常終了の文と segfault の語）と、メモリの割り当ての失敗
# （Rust の handle_alloc_error の文）。veil の "Server startup aborted"（起動の拒否）は panic ではないので abort は見ない
RX_PANIC_RE='panicked|RUST_BACKTRACE|fatal runtime error|overflowed its stack|segfault|Segmentation fault'
RX_ALLOCFAIL_RE='memory allocation of [0-9]+ bytes failed'
REPORT="${RESULTS_DIR}/resource_exhaustion_report.txt"

mkdir -p "${RESULTS_DIR}"

if [[ "${SKIP_RESOURCE_EXHAUSTION:-1}" == "1" ]]; then
    echo "resource_exhaustion: skipped (SKIP_RESOURCE_EXHAUSTION=1)" | tee "${REPORT}"
    exit 0
fi

cleanup_rx() { docker rm -f "${RX_CONTAINER}" >/dev/null 2>&1 || true; }
trap cleanup_rx EXIT

: >"${REPORT}"
echo "resource_exhaustion start cpus=${RX_CPUS} pids=${RX_PIDS} nofile=${RX_NOFILE}" | tee -a "${REPORT}"

docker network inspect "${NET_NAME}" >/dev/null 2>&1 || docker network create "${NET_NAME}" >/dev/null

# GitHub Actions では NOTE・findings・メモリを採れなかったことを実行のページにも出す（緑のジョブのログだけだと見落とす）
annotate() { # $1=warning|error $2=本文
    if [[ "${GITHUB_ACTIONS:-}" == "true" ]]; then
        echo "::$1 title=resource_exhaustion::$2"
    fi
}

# "128m"・"1g"・"512k"・バイト数を MiB の整数にする（docker の --memory の書き方のうち、整数と k・m・g〈b は任意〉だけ）。
# それ以外（64mib・1.5g 等。docker は受け付ける）は FAIL の行を書いて止まる。
mem_to_mib() {
    local v n
    v="$(printf '%s' "$1" | tr '[:upper:]' '[:lower:]')"
    if [[ ! "${v}" =~ ^([0-9]+)([kmg]?)b?$ ]]; then
        echo "resource_exhaustion: FAIL (invalid memory value: $1)" | tee -a "${REPORT}" >&2
        return 1
    fi
    n=$((10#${BASH_REMATCH[1]}))
    case "${BASH_REMATCH[2]}" in
        g) echo $((n * 1024)) ;;
        m) echo "${n}" ;;
        k) echo $((n / 1024)) ;;
        *) echo $((n / 1048576)) ;;
    esac
}

# コンテナの cgroup v2 のディレクトリ。$1=コンテナの ID、$2=ホストから見た PID。無ければ空。
# 先にホストの /proc/<PID>/cgroup（"0::<パス>"）で引く（docker のドライバ・cgroup-parent によらない。GitHub のランナーは
# cgroup-parent が /actions_job で、引けるのはこの方法だけ）。パスにコンテナの ID が無ければ別のプロセスなので使わない
# （docker のデーモンが別の PID 名前空間にいる構成）。引けなければ docker の systemd（system.slice/docker-<ID>.scope）と
# cgroupfs（docker/<ID>）のドライバの既定の置き場所を見る。
rx_cgroup_dir() {
    local id="$1" pid="$2" rel d
    if [[ -n "${id}" && "${pid}" =~ ^[1-9][0-9]*$ ]]; then
        rel="$(sed -n 's/^0:://p' "/proc/${pid}/cgroup" 2>/dev/null || true)"
        if [[ "${rel}" == *"${id}"* && -r "${RX_CGROUP_ROOT}${rel}/memory.stat" ]]; then
            echo "${RX_CGROUP_ROOT}${rel}"
            return 0
        fi
    fi
    for d in "${RX_CGROUP_ROOT}/system.slice/docker-${id}.scope" "${RX_CGROUP_ROOT}/docker/${id}"; do
        if [[ -n "${id}" && -r "${d}/memory.stat" ]]; then
            echo "${d}"
            return 0
        fi
    done
    return 0
}

# memory.stat の anon（ヒープ・スタック）と sock（コンテナに課金されたソケットのバッファ）の最大と、memory.events の
# max（上限に当たって回収した回数）・oom_kill を RX_SAMPLE_INTERVAL ごとに採り、採るたびに
# "<anon の最大> <sock の最大> <max> <oom_kill>" を $2 へ書く。cgroup が消える（コンテナが止まる）か kill で終わる。
rx_sample_memory() {
    local dir="$1" out="$2" anon_max=0 sock_max=0 ev_max=0 ev_oom=0 stat anon sock ev m k
    # kill（TERM）は今のコマンドを終えてから受ける（書きかけの空のファイルを残さない）
    trap 'exit 0' TERM
    while [[ -r "${dir}/memory.stat" ]]; do
        stat="$(awk '$1 == "anon" { a = $2 } $1 == "sock" { s = $2 } END { print a + 0, s + 0 }' "${dir}/memory.stat" 2>/dev/null || true)"
        anon="${stat%% *}"
        sock="${stat##* }"
        if [[ "${anon}" =~ ^[0-9]+$ ]] && ((anon > anon_max)); then anon_max="${anon}"; fi
        if [[ "${sock}" =~ ^[0-9]+$ ]] && ((sock > sock_max)); then sock_max="${sock}"; fi
        # memory.events は単調に増える数なので、読めなかったときの 0 で前の値を消さないよう最大を持つ
        ev="$(awk '$1 == "max" { m = $2 } $1 == "oom_kill" { k = $2 } END { print m + 0, k + 0 }' "${dir}/memory.events" 2>/dev/null || true)"
        m="${ev%% *}"
        k="${ev##* }"
        if [[ "${m}" =~ ^[0-9]+$ ]] && ((m > ev_max)); then ev_max="${m}"; fi
        if [[ "${k}" =~ ^[0-9]+$ ]] && ((k > ev_oom)); then ev_oom="${k}"; fi
        echo "${anon_max} ${sock_max} ${ev_max} ${ev_oom}" >"${out}"
        sleep "${RX_SAMPLE_INTERVAL}"
    done
}

# バイトを "12.3MiB" にする
fmt_mib() { awk -v b="$1" 'BEGIN { printf "%.1fMiB", b / 1048576 }'; }

# wrk の出力の要求の数と rps（"<要求の数> <rps>"）。wrk が結果を書かなかった（走らなかった）ときは "- n/a"。
# wrk 4.x は最初の接続に失敗すると結果を書かずに "unable to connect to <ホスト>:<ポート> <理由>" で終わる（応答しないのと
# 同じなので要求 0 に数える）
rx_wrk_counts() {
    local reqs rps
    reqs="$(sed -n 's/^ *\([0-9][0-9]*\) requests in .*/\1/p' <<<"$1")"
    rps="$(sed -n 's/^Requests\/sec: *\([0-9][0-9.]*\).*/\1/p' <<<"$1")"
    reqs="${reqs%%$'\n'*}"
    rps="${rps%%$'\n'*}"
    if [[ -z "${reqs}" ]] && grep -q '^unable to connect to ' <<<"$1"; then
        reqs=0
    fi
    echo "${reqs:--} ${rps:-n/a}"
}

# コンテナの状態を 1 回で読む（"<Status> <OOMKilled> <ExitCode>"。読めなければ "absent ? ?"）。状態と終わり方を別々に読むと、
# その間に止まった段を「動いている」のまま数え得る
rx_state() {
    docker inspect -f '{{.State.Status}} {{.State.OOMKilled}} {{.State.ExitCode}}' "${RX_CONTAINER}" 2>/dev/null || echo "absent ? ?"
}

# コンテナのログ（パイプの grep -q は pipefail で一致を取りこぼし得るので、先に読んでから探す）
rx_logs() { docker logs "${RX_CONTAINER}" 2>&1 || true; }

# 止まったコンテナの終わり方: panic・oomkill・allocfail・exited。$1=ログ、$2=OOMKilled、$3=終了コード。
# docker の OOMKilled はコンテナの終了と別のイベントで立つので遅れ得る。この試験の間にコンテナへ SIGKILL を送るものは
# OOM killer の他に無いので、終了コード 137 も OOM kill に数える。
rx_dead_reason() {
    if grep -qiE "${RX_PANIC_RE}" <<<"$1"; then
        echo panic
    elif [[ "$2" == "true" || "$3" == "137" ]]; then
        echo oomkill
    elif grep -qE "${RX_ALLOCFAIL_RE}" <<<"$1"; then
        echo allocfail
    else
        echo exited
    fi
}

# 段の結果を ok・note（境目の記録）・finding（起票対象）に分ける。$1=結果の行、$2=段の MiB、$3=下限の MiB。
# 出力: "ok" か "note <理由>" か "finding <理由>"
rx_verdict() {
    local line="$1" mem_mib="$2" floor_mib="$3" startup runtime reqs hits
    startup="$(sed -n 's/.* startup=\([^ ]*\).*/\1/p' <<<"${line}")"
    runtime="$(sed -n 's/.* runtime=\([^ ]*\).*/\1/p' <<<"${line}")"
    reqs="$(sed -n 's/.* reqs=\([0-9]*\).*/\1/p' <<<"${line}")"
    hits="$(sed -n 's/.* limit_hits=\([0-9]*\).*/\1/p' <<<"${line}")"
    case "${startup}:${runtime}" in
        *:panic) echo "finding panic" ;;
        fail:n/a) echo "finding コンテナを作れなかった" ;;
        fail:*) echo "finding 起動に失敗（runtime=${runtime}）" ;;
        ok:ok) echo "ok" ;;
        ok:oomkill)
            if [[ -z "${reqs}" ]] || ((reqs == 0)); then
                echo "finding 要求を 1 件もさばかずに OOM kill（負荷の前か、負荷の間の要求が 0）"
            elif ((mem_mib >= floor_mib)); then
                echo "finding 負荷の下で OOM kill"
            else
                echo "note 負荷の下で OOM kill"
            fi
            ;;
        ok:hang)
            # 負荷をさばいた後にだけ付く（要求が 0 なら noload）
            if ((mem_mib >= floor_mib)); then
                echo "finding 負荷の後に応答しない"
            elif [[ -n "${hits}" ]] && ((hits > 0)); then
                echo "note 負荷の後に応答しない（cgroup の上限に当たった）"
            else
                echo "finding 負荷の後に応答しない（cgroup の上限に当たっていないか、メモリを採れなかった）"
            fi
            ;;
        ok:allocfail) echo "finding メモリの割り当てに失敗して終了（cgroup の上限は割り当ての失敗でなく OOM kill になる）" ;;
        ok:noload) echo "finding 負荷を掛けられなかった（wrk が走らなかったか、負荷の間の要求が 0）" ;;
        ok:noprobe) echo "finding 負荷の後の確認を走らせられなかった（探りの wrk が結果を書かない）" ;;
        *) echo "finding 負荷の下で終了（runtime=${runtime}）" ;;
    esac
}

# 単一メモリ制約で 1 回検証する。
# 出力: "<mem> startup=<ok|fail> runtime=<ok|oomkill|allocfail|hang|noload|noprobe|panic|exited|n/a> exit=<code>
#        [ reqs=<要求の数|-> rps=<rps> <メモリ>]"
# hang は負荷をさばいた後の探りに応えないこと、noload は wrk が走らなかったか負荷の間の要求が 0 だったこと、noprobe は
# 負荷の後の探りの wrk が結果を書かなかったこと。メモリは "anon_max=… sock_max=… limit_hits=…（memory.events の max）
# oom_kill=…[ cg_peak=…]"（cg_peak は memory.peak でページキャッシュを含み、cgroup が残っている段だけ）か、採れなかったとき
# "mem=n/a"。コンテナが止まると cgroup が先に消えるので、OOM kill の段の値は最後に採れた分（下限）
run_one() {
    local mem="$1"
    cleanup_rx

    # --- 起動フェーズ ---
    if ! docker run -d --name "${RX_CONTAINER}" --network "${NET_NAME}" \
        --read-only \
        --memory "${mem}" --memory-swap "${mem}" \
        --cpus "${RX_CPUS}" --pids-limit "${RX_PIDS}" \
        --ulimit "nofile=${RX_NOFILE}:${RX_NOFILE}" \
        --tmpfs /var/cache/veil:rw,noexec,nosuid,uid=65532,gid=65532,size=32m \
        --tmpfs /var/tmp/veil:rw,noexec,nosuid,uid=65532,gid=65532,size=16m \
        -v "${DOCKER_DIR}/assets/conf.d/config.toml:/etc/veil/conf.d/config.toml:ro" \
        -v "${DOCKER_DIR}/assets/ssl:/etc/veil/ssl:ro" \
        -v "${DOCKER_DIR}/assets/www:/var/www:ro" \
        --security-opt "seccomp=${SECCOMP}" \
        "${VEIL_IMAGE}" >/dev/null 2>>"${REPORT}"; then
        echo "${mem} startup=fail runtime=n/a exit=create-error"
        return
    fi

    local rx_ip
    rx_ip=$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "${RX_CONTAINER}" 2>/dev/null || true)
    sleep 3

    # 起動フェーズで即死していないか（起動失敗 vs 稼働中枯渇の切り分け）。
    local st oom exit_code
    read -r st oom exit_code <<<"$(rx_state)"
    if [[ "${st}" != "running" ]]; then
        echo "${mem} startup=fail runtime=$(rx_dead_reason "$(rx_logs)" "${oom}" "${exit_code}") exit=${exit_code}"
        return
    fi

    # 段ごとのメモリの最大（合否には使わない。下限からの余裕と、ランナーの速さによる差を見るための記録）
    local cid cpid cg_dir="" sample_file="" sampler=""
    cid=$(docker inspect -f '{{.Id}}' "${RX_CONTAINER}" 2>/dev/null || true)
    cpid=$(docker inspect -f '{{.State.Pid}}' "${RX_CONTAINER}" 2>/dev/null || true)
    cg_dir="$(rx_cgroup_dir "${cid}" "${cpid}")"
    if [[ -n "${cg_dir}" ]]; then
        sample_file="$(mktemp "${RESULTS_DIR}/.rx_mem.XXXXXX")"
        rx_sample_memory "${cg_dir}" "${sample_file}" >/dev/null 2>&1 &
        sampler=$!
    fi

    # --- 稼働中枯渇フェーズ: 高並行負荷（FD/PID/メモリ圧迫）---
    local wrk_out="" reqs="-" rps="n/a"
    if [[ -n "${rx_ip}" ]]; then
        wrk_out="$(docker run --rm --network "${NET_NAME}" williamyeh/wrk:latest \
            -t4 -c400 -d20s --timeout 5s "https://${rx_ip}:443/" 2>&1 || true)"
        printf '%s\n' "${wrk_out}" >>"${REPORT}"
        read -r reqs rps <<<"$(rx_wrk_counts "${wrk_out}")"
    fi

    # 負荷の後もしばらく見る（OOM kill が負荷の終わりの後に来ることがある）。メモリの記録も続ける
    local waited=0
    read -r st _ _ <<<"$(rx_state)"
    while [[ "${st}" == "running" ]] && ((waited < RX_SETTLE_SECS * 2)); do
        sleep 0.5
        waited=$((waited + 1))
        read -r st _ _ <<<"$(rx_state)"
    done

    # 負荷をさばいて（要求が 1 以上）まだ動いていれば、応答するかを確かめる（1 本の接続で 2 秒。応えなければ 1 回だけやり直す。
    # どこかの回の要求が 0〈wrk の "unable to connect" を含む〉なら fail、どの回も wrk が結果を書かなければ error）
    local probe="n/a"
    if [[ "${st}" == "running" && "${reqs}" =~ ^[0-9]+$ ]] && ((reqs > 0)); then
        local try p_out p_reqs saw_zero=0
        for try in 1 2; do
            p_out="$(docker run --rm --network "${NET_NAME}" williamyeh/wrk:latest \
                -t1 -c1 -d2s --timeout 2s "https://${rx_ip}:443/" 2>&1 || true)"
            read -r p_reqs _ <<<"$(rx_wrk_counts "${p_out}")"
            if [[ "${p_reqs}" =~ ^[0-9]+$ ]] && ((p_reqs > 0)); then
                probe="ok"
                break
            fi
            if [[ "${p_reqs}" == "0" ]]; then
                saw_zero=1
            fi
            printf 'probe %s (try %s):\n%s\n' "${mem}" "${try}" "${p_out}" >>"${REPORT}"
        done
        if [[ "${probe}" != "ok" ]]; then
            if ((saw_zero)); then probe="fail"; else probe="error"; fi
        fi
    fi

    # メモリの記録を止めて読む（memory.peak は cgroup が残っている間だけ読める）
    local mem_note=" mem=n/a"
    if [[ -n "${sampler}" ]]; then
        local peak="" anon_max="" sock_max="" ev_max="" ev_oom=""
        peak="$(cat "${cg_dir}/memory.peak" 2>/dev/null || true)"
        kill "${sampler}" 2>/dev/null || true
        wait "${sampler}" 2>/dev/null || true
        read -r anon_max sock_max ev_max ev_oom <"${sample_file}" 2>/dev/null || true
        rm -f "${sample_file}"
        if [[ "${anon_max}" =~ ^[0-9]+$ ]]; then
            mem_note=" anon_max=$(fmt_mib "${anon_max}") sock_max=$(fmt_mib "${sock_max:-0}") limit_hits=${ev_max:-0} oom_kill=${ev_oom:-0}"
            if [[ "${peak}" =~ ^[0-9]+$ ]]; then
                mem_note+=" cg_peak=$(fmt_mib "${peak}")"
            fi
        fi
    fi

    # 終わり方は、メモリの記録を止めた後に 1 回で読んだ状態で決める
    local exit1 runtime logs
    read -r st oom exit1 <<<"$(rx_state)"
    logs="$(rx_logs)"
    if [[ "${st}" != "running" ]]; then
        runtime="$(rx_dead_reason "${logs}" "${oom}" "${exit1}")"
    elif grep -qiE "${RX_PANIC_RE}" <<<"${logs}"; then
        runtime="panic" # タスクの panic は捕まえて動き続けるので、動いていてもログを見る
    elif [[ "${reqs}" == "-" ]] || ((reqs == 0)); then
        runtime="noload" # wrk が走らなかった（IP を引けない・wrk のコンテナが動かない等）か、負荷の間に 1 件も応答しなかった
    elif [[ "${probe}" == "fail" ]]; then
        runtime="hang"
    elif [[ "${probe}" == "ok" ]]; then
        runtime="ok" # 制約下でも生存（過負荷は接続拒否/エラーで吸収）
    else
        runtime="noprobe" # 負荷の後の確認を走らせられなかった（探りの wrk が結果を書かない・状態を読めない等）
    fi
    echo "${mem} startup=ok runtime=${runtime} exit=${exit1} reqs=${reqs} rps=${rps}${mem_note}"
}

sweep="${RX_MEMORY_SWEEP}"
[[ "${SKIP_RESOURCE_EXHAUSTION_SWEEP:-0}" == "1" ]] && sweep="${RX_MEMORY}"
if [[ -z "${RX_MEMORY_FLOOR}" ]]; then
    RX_MEMORY_FLOOR="64m"
    [[ "${SKIP_RESOURCE_EXHAUSTION_SWEEP:-0}" == "1" ]] && RX_MEMORY_FLOOR="${RX_MEMORY}"
fi
echo "== メモリスイープ（起動失敗 vs 稼働中枯渇の閾値探索。合否の下限 ${RX_MEMORY_FLOOR}）==" | tee -a "${REPORT}"
floor_mib="$(mem_to_mib "${RX_MEMORY_FLOOR}")"
findings=0
notes=0
for mem in ${sweep}; do
    mem_mib="$(mem_to_mib "${mem}")"
    line="$(run_one "${mem}")"
    echo "  ${line}" | tee -a "${REPORT}"
    if [[ "${line}" == *"startup=ok"* && "${line}" == *" mem=n/a"* ]]; then
        annotate warning "${mem}: メモリの最大を採れなかった（コンテナの cgroup v2 が見つからない）"
    fi
    verdict="$(rx_verdict "${line}" "${mem_mib}" "${floor_mib}")"
    case "${verdict}" in
        finding*)
            # panic・起動の失敗・下限以上の段のメモリの枯渇・メモリの枯渇でない終了・負荷が掛からないことは
            # Graceful Degradation 違反か、試験が走っていない
            echo "  WARNING: ${mem} で ${verdict#finding }（backlog 起票対象）" | tee -a "${REPORT}"
            annotate error "${mem}: ${verdict#finding }"
            findings=$((findings + 1))
            ;;
        note*)
            echo "  NOTE: ${mem} は合否の下限 ${RX_MEMORY_FLOOR} より小さい段（${verdict#note }。境目の記録で、合否に数えない）" | tee -a "${REPORT}"
            annotate warning "${mem}: ${verdict#note }（合否の下限 ${RX_MEMORY_FLOOR} より小さい段なので合否に数えない）"
            notes=$((notes + 1))
            ;;
    esac
    if [[ "${verdict}" != "ok" ]]; then
        logs="$(rx_logs)"
        grep -iE "${RX_PANIC_RE}|${RX_ALLOCFAIL_RE}" <<<"${logs}" | head -n 5 | tee -a "${REPORT}" || true
    fi
done

# io_uring SQ/CQ リング飽和については、B-24（SQ 満杯時の I/O Future 永久ハング）を
# 本フェーズの設計中に検出・修正済み。ここでは cgroup 圧迫で CQ 溢れ経路を間接的に加圧する。
echo "resource_exhaustion: done (findings=${findings}; notes=${notes}; floor=${RX_MEMORY_FLOOR}; SQ/CQ 飽和は B-24 で修正済み)" | tee -a "${REPORT}"
# lib/report.sh の suite_summary.json は「<フェーズ>: FAIL」の行を先に見て failed に、「<フェーズ>: ok」の行で passed にする
# （JUnit の方は FAIL の行を見ない。どちらも ok の行が無いだけだと、レポートの別の行の語で skipped に数えられ得る。B-506）
if [[ "${findings}" -gt 0 ]]; then
    echo "resource_exhaustion: FAIL (findings=${findings})" | tee -a "${REPORT}"
elif [[ "${notes}" -gt 0 ]]; then
    echo "resource_exhaustion: ok (notes=${notes})" | tee -a "${REPORT}"
else
    echo "resource_exhaustion: ok" | tee -a "${REPORT}"
fi
