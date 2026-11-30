#!/usr/bin/env bash
# h3spec の出力を既知の失敗の一覧と照らす（h3spec_run.sh が source する。自己試験も同じ関数を通す）。
#
#   h3spec_verdict <h3spec の出力を含むレポート> <既知の失敗の一覧>
#
# 標準出力に 1 行ずつ結果を書く:
#   UNEXPECTED <理由>   一覧の外の失敗・件数の不足・要約の行が無い・失敗の一覧と要約の食い違い
#   NOTE <理由>         一覧にあるケースが通るようになった・ケースが増えた（一覧の見直しを促すだけ）
# UNEXPECTED が 1 行でもあれば 1 を、無ければ 0 を返す。

h3spec_verdict() {
    local report="$1" known="$2"
    local unexpected=0

    local expected
    expected="$(sed -n 's/^examples=\([0-9][0-9]*\)$/\1/p' "${known}" | head -1)"
    if [[ -z "${expected}" ]]; then
        echo "UNEXPECTED the known-failures list has no examples=<n> line (${known})"
        return 1
    fi

    # 要約の行（「49 examples, 11 failures」）。無ければ h3spec は最後まで走っていない
    local summary examples summary_failures
    summary="$(grep -E '^[0-9]+ examples?, [0-9]+ failures?' "${report}" | tail -1 || true)"
    if [[ -z "${summary}" ]]; then
        echo "UNEXPECTED no summary line: h3spec did not run to the end"
        return 1
    fi
    examples="${summary%% *}"
    summary_failures="$(sed -E 's/^[0-9]+ examples?, ([0-9]+) failures?.*/\1/' <<<"${summary}")"
    if [[ "${examples}" -lt "${expected}" ]]; then
        echo "UNEXPECTED only ${examples} examples ran (expected ${expected})"
        unexpected=1
    elif [[ "${examples}" -gt "${expected}" ]]; then
        echo "NOTE ${examples} examples ran (the list expects ${expected}); update the list"
    fi

    # 失敗したケース（「Failures:」の節の「  N) <説明>」）。説明は記号を含むので固定文字列で比べる
    local -a failed=()
    local line
    while IFS= read -r line; do
        failed+=("${line}")
    done < <(sed -n -E 's/^  [0-9]+\) (.*)$/\1/p' "${report}")
    if [[ "${#failed[@]}" -ne "${summary_failures}" ]]; then
        echo "UNEXPECTED the summary reports ${summary_failures} failures but ${#failed[@]} are listed"
        unexpected=1
    fi
    local desc
    for desc in "${failed[@]}"; do
        if ! grep -Fxq -- "${desc}" "${known}"; then
            echo "UNEXPECTED new failure: ${desc}"
            unexpected=1
        fi
    done

    # 一覧にあるのに失敗しなかったケース（直った。一覧を見直す）
    while IFS= read -r line; do
        [[ -z "${line}" || "${line}" == \#* || "${line}" == examples=* ]] && continue
        local hit=0
        for desc in "${failed[@]}"; do
            [[ "${desc}" == "${line}" ]] && { hit=1; break; }
        done
        [[ "${hit}" -eq 1 ]] || echo "NOTE known failure now passes: ${line}; update the list"
    done <"${known}"

    return "${unexpected}"
}
