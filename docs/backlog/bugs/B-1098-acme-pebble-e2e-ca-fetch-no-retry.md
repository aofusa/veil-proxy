# B-1098: ACME の E2E が CA の取得の失敗で無言で落ちる

**状態: 完了（2026-12-24）**。優先度 P4（試験・CI）。

- 場所・領域: 試験・CI

## 事実

ACME の E2E（`tests/acme/pebble_e2e.sh`）が、試験用 CA を raw.githubusercontent から 1 回きりで取り、失敗すると無言の exit 22 で落ちる（nightly 51683809127 の privileged e2e (epoll)。同じ実行の io_uring の側は成功）。やり直しと、失敗の文を足した
