# B-694: 自己完結型 E2E の kTLS の場合が、カーネルの tls モジュールが無いと黙って飛ばされ、CI で走ったかが分からない

**状態: 未着手（2026-12-20。B-661・B-626 の確かめで気付いた。コードとワークフローの読み）**

## 事象

- 自己完結型 E2E（`tests/standalone/`）の kTLS の場合（`b626r3_ktls_listener` を通る B-626 の見直しの試験、b520 の
  kTLS の上流、B-661 の kTLS の場合）は、`/proc/sys/net/ipv4/tcp_available_ulp` に `tls` が無いと
  `skipped the kTLS listener: the kernel tls ULP is not available` を標準エラーへ出して、その場合を回さずに成功で終わる。
- 成功した試験の標準エラーは cargo が捨てるので、GitHub のログには「ok」しか残らない。nightly の「standalone e2e」と
  ci の単体のジョブは、カーネルの `tls` モジュールを読み込む段（`modprobe tls`）を持たない。
- そのため、GitHub のランナーで kTLS の場合が実際に走ったのか、飛ばされたのかを、ログから確かめられない
  （ランナーのイメージがモジュールを読み込んでいるかは確かめていない）。手元（aofish の WSL2・BSD のゲストの
  FreeBSD）では走っている。

## 直し方（案）

1. ワークフロー（nightly の「standalone e2e」・「privileged e2e」、ci の単体と E2E のジョブ）に `sudo modprobe tls` の段を足し、
   `tcp_available_ulp` の中身をログへ出す。
2. Landlock と同じ形の環境変数（`VEIL_E2E_REQUIRE_KTLS=1`）を足す: 立っているときは、kTLS の場合を飛ばす所で
   飛ばさずに失敗させる。飛ばす判定は 1 つの補助関数へ集める（b520・B-626・B-661 の場合が同じ関数を通る）。
3. nightly と ci でその変数を立てる（Linux の `ktls` の feature のビルドのジョブだけ）。

## 受け入れ条件

- GitHub の nightly と ci で kTLS の場合が走り、モジュールが無ければジョブが失敗する。
- 変数を立てない手元の実行（モジュールの無い環境）は、今までどおり飛ばして成功する。

## 関連

- [B-661](B-661-pooled-tls-upstream-with-unread-close-notify-or-stale-response-reused.md)・[B-626](B-626-h1-relay-drops-pipelined-bytes-after-request-body.md)・
  [B-259](B-259-ktls-rx-control-record-eio.md)（kTLS の E2E が CI の外にあった経緯）・
  [F-345](../features/F-345-landlock-narrow-ruleset-for-outside-threads.md)（`VEIL_E2E_REQUIRE_LANDLOCK` の形）
