# B-578: container_security の `run.sh` のイメージのビルドが止まると、ジョブの時間切れ（120 分）まで待つ

**状態: 修正済み（2026-12-08、fix/v0120-tickets-b577。nightly の `run.sh (glibc)` が時間切れまで止まって見つけた）**

## 事象

- 2026-12-07 の nightly（run 47753420572）の `run.sh (glibc)` は、05:16 に `ハーネスイメージをビルド: veil-sec-harness:local` を
  出した後、何も出さないまま 07:03 にキャンセルされた（ジョブの `timeout-minutes: 120`）。残っていた孤児のプロセスは `docker` と
  `docker-buildx`。veil のコードとは関係が無い（ビルドの基盤の側で止まった）。
- 止まっても検査が失敗にならず、2 時間待ってから「キャンセル」になるので、原因が見えにくく、後続の検査も走らない。

## 原因

- `tools/container_security/lib/common.sh` の `build_harness_image` の `docker build` に上限が無かった。`chaos/syscall_chaos.sh`・
  `chaos/e2e_sanitizer_chaos.sh` の `docker build -q` も同じ。

## 修正

- `lib/common.sh`: `DOCKER_BUILD_TIMEOUT_SEC`（既定 1800 秒）を足し、`build_harness_image` の `docker build` を
  `timeout --kill-after=30` で包む。時間切れ（終了コード 124・137）は `die` で「ハーネスイメージのビルドが … 秒で終わらず、
  打ち切りました（`DOCKER_BUILD_TIMEOUT_SEC` で変えられます）」、ほかの失敗は「ハーネスイメージのビルドに失敗しました（終了コード …）」と
  段の名前を出す（`run.sh`・`run_h2spec.sh` が呼ぶ）。
- 既定の 1800 秒の理由: ハーネスのイメージは Rust のツール（`cargo build --release --bins`。clang・cmake を入れる段を含む）を
  キャッシュ無しでビルドし、数分から十数分かかる。その 2 倍以上の余裕を見つつ、ジョブの時間切れ（120 分）よりはるかに短くする。
- `chaos/syscall_chaos.sh`・`chaos/e2e_sanitizer_chaos.sh` の `docker build -q`（apt のインストールだけ）にも同じ上限を付けた
  （既存の `cannot_run` の失敗の扱いはそのまま）。ビルドする中身は変えていない。
- `tools/container_security/README.md` の「タイムアウト・ポーリング」の表に `DOCKER_BUILD_TIMEOUT_SEC` を足した。

## 確認

- `bash -n`（3 つの台本）。`shellcheck` はこの環境に無い。止まったビルドでの実地の確認はしていない（nightly で見る）。

## 関連

- B-217（`run.sh` の集計）・B-509（カオスの待ち）
