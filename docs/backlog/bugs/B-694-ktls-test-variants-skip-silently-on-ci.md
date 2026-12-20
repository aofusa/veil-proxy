# B-694: 自己完結型 E2E の kTLS の場合が、カーネルの tls モジュールが無いと黙って飛ばされ、CI で走ったかが分からない

**状態: 修正済み（2026-12-20。B-661・B-626 の確かめで気付いた。コードとワークフローの読み。GitHub のランナーで確かめた）**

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

## 対応（2026-12-20）

- 飛ばす判定を `tests/standalone/mod.rs` の `ktls_case_runs()` へ集めた。Linux の `ktls` の feature のビルドで、`tcp_available_ulp` に
  `tls` があれば true。無いときは、既定では今までと同じ理由を標準エラーへ出して false（飛ばす）。`VEIL_E2E_REQUIRE_KTLS=1` のときは
  ULP の名前と `modprobe tls` を挙げた panic で失敗させる。Linux 以外・`ktls` の無いビルドは、変数によらず panic せずに false。
  通る試験: `b520_route_mtls_upstream_over_ktls`（`tests/standalone_e2e.rs`）と、`b626r3_ktls_listener()`（中身は `ktls_case_runs()`）を
  呼ぶ `tests/standalone/route_preview_tests.rs` の B-626 の見直し 3・4 の 2 つの試験。B-661 の試験（`parity_tests.rs`）には kTLS の場合が
  無い（設定は `ktls_enabled = false` だけ）。`tests/e2e_tests/`（`e2e_setup.sh` が回す E2E）の `is_ktls_available` は別の仕組み
  （`/proc/modules` も見る。稼働中のサーバへ繋ぐ試験）で、この変数の対象にしていない。
- nightly の `standalone-e2e`・`privileged-e2e` に、`sudo modprobe tls` → `tcp_available_ulp` をログへ出す → `tls` が無ければ失敗、の
  段を足した。`VEIL_E2E_REQUIRE_KTLS: "1"` は `standalone-e2e` の試験の段と、`privileged-e2e` の `sudo env ... unshare` の段に立てた。
  ci.yml の `test`（`full` の単体・結合）は kTLS の場合を回す試験を持たないので、足していない（この補助関数を通る試験を ci.yml の
  ジョブへ足すときに、同じ段と変数を足す）。
- `docs/dev/workflow-and-testing.md` に変数と規則を書いた。

## 受け入れ条件

- GitHub の nightly と ci で kTLS の場合が走り、モジュールが無ければジョブが失敗する。
- 変数を立てない手元の実行（モジュールの無い環境）は、今までどおり飛ばして成功する。

## GitHub での確かめ（2026-12-20）

- 枝の nightly（実行 50563658426）: `sudo modprobe tls` の後の `tcp_available_ulp` は `espintcp mptcp tls`。「standalone e2e」は
  io_uring・epoll とも 200 passed で、`b520_route_mtls_upstream_over_ktls`・B-626 の見直しの 2 本が `VEIL_E2E_REQUIRE_KTLS=1` の
  下で走って通った。「privileged e2e」も両方成功。GitHub のランナーのカーネルは tls のモジュールを持つ。

## 関連

- [B-661](B-661-pooled-tls-upstream-with-unread-close-notify-or-stale-response-reused.md)・[B-626](B-626-h1-relay-drops-pipelined-bytes-after-request-body.md)・
  [B-259](B-259-ktls-rx-control-record-eio.md)（kTLS の E2E が CI の外にあった経緯）・
  [F-345](../features/F-345-landlock-narrow-ruleset-for-outside-threads.md)（`VEIL_E2E_REQUIRE_LANDLOCK` の形）
