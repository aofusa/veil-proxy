# docs/dev — 開発者向けの設計制約・不変条件・作業規約

[AGENTS.md](../../AGENTS.md) は不変の憲章（設計哲学・ホットパス絶対規則・基本境界ガードレール）だけを持ち、変更できない
（`tools/lint/check-agents-md.py` が CI で検査する）。個別の設計制約・不変条件・バグの再発防止の規則・作業規約・
ビルドとテスト・計測の原則は、このディレクトリに置く。**新しい規則や教訓は、`AGENTS.md` ではなくここへ追記する。**

## 文書の一覧

| 文書 | 内容 |
|---|---|
| [runtime-and-platforms.md](runtime-and-platforms.md) | ランタイム・プラットフォーム / reactor 固有 / リスナー・ワーカー / アロケータ・メモリ |
| [protocols-and-proxy.md](protocols-and-proxy.md) | TLS・暗号 / HTTP/1.1・HTTP/2・HTTP/3・静的配信・プロキシ / プロトコル準拠・vendoring の差分 |
| [security-and-ops.md](security-and-ops.md) | サンドボックス・脆弱性検査 / API ライブラリ・制御プレーン / 配布 |
| [workflow-and-testing.md](workflow-and-testing.md) | 行動指針 / コーディング規約 / 作業フロー / 禁止事項 / ビルド・テスト / 計測の原則（交互 A/B） |

作業の前に、触る領域の文書を読む。[workflow-and-testing.md](workflow-and-testing.md) は、領域にかかわらずどの作業でも読む。
変更・レビューでは、憲章と、該当する文書の不変条件の両方に反しないかを確かめる。

## 追記の運用

- **書く場所**: 上の表で領域の合う文書の、合う節の末尾へ箇条書きで足す。合う節が無ければ節を足す。どの文書にも合わない
  領域が増えたら文書を足し、上の一覧に載せる。`AGENTS.md` には書かない（`## ディレクトリ構成` の章だけは、リポジトリの
  ディレクトリ構成が変わったときに最小限に直す。チケット番号・依存のバージョン番号は書かない）。
- **書き方**: 「何を守るか」を 1〜3 行で書き、理由（実測値・事故）は括弧内のチケット番号で指す。経緯の詳細はチケット
  （`docs/backlog/`）に書く。ここは現役の規則だけを持ち、古くなった規則は消す（消す前に、規則の文面と消す理由を該当の
  チケットへ書く。2026-12 までの文面は `docs/history/` にも在る）。
- **利用者に見える契約**（設定キー・CLI・メトリクス名・プロトコル範囲）は [docs/guide/](../guide/README.md)（英日）と
  [examples/config.toml](../../examples/config.toml) に書く。`docs/guide/` は利用者向けで、チケット番号・内部の実装・
  `docs/backlog/` への参照を書けない（`tools/lint/check-user-docs.py` が検査する）。開発者向けの不変条件はここに書く。
- **検査**: `python3 tools/lint/check-agents-md.py` が、`AGENTS.md` の憲章（`## ディレクトリ構成` より前）が変わって
  いないこと、`## ディレクトリ構成` の章が表 1 つだけで、チケット番号・版番号が無く、1 列目に書いたパスが在ること、
  `AGENTS.md` とこのディレクトリの文書の相対リンクが切れていないことを確かめる（表の 2 列目の文の中身は機械では見ない。
  規則を書き込んでいないかはレビューで見る）。憲章そのものの改定は、リポジトリの所有者が明示的に承認したときだけ行う
  （承認を受けた人が `--print-hash` の値で検査の `FROZEN_SHA256` を書き換える。作業の中で書き換えない）。憲章がリンクする
  文書（`docs/dev/README.md`・`docs/guide/README.md`・`examples/config.toml` など）を動かす・名前を変えるのも、憲章の改定になる。

## 背景の資料

憲章にする前の AGENTS.md の冒頭は、次の文だった（参照先の一覧は今も同じ）。

> AI エージェントおよびコントリビュータ向けの **最小指針**。利用者向けの説明は [README.md](../../README.md) と
> [docs/guide/](../guide/README.md)（日本語は [docs/guide/ja/](../guide/ja/README.md)）、フィーチャー定義は
> [Cargo.toml](../../Cargo.toml) の `[features]`。各規則の背景（実測値・事故の経緯）は
> [docs/history/](../history/README.md) と `docs/backlog/` の各チケットにある。

詳細な経緯は括弧内のチケットと [docs/history/AGENTS-archive-2026-10.md](../history/AGENTS-archive-2026-10.md)。
憲章にする前（2026-12）の AGENTS.md の全文は [docs/history/AGENTS-archive-2026-12.md](../history/AGENTS-archive-2026-12.md)。

## 憲章にする前の文面（プロジェクトの事実・設計哲学・ホットパス絶対規則）

今の文面は [AGENTS.md](../../AGENTS.md) にある。憲章は、ファイルの場所が変わっても書き換えずに済むよう、ファイル単位の
パスを本文に持たない（場所は `## ディレクトリ構成` の表）。憲章にする前は、次のようにファイルの場所つきで書いていた。

プロジェクトの事実:

> - クレート名 `veil`（ディレクトリ名 `veil-proxy`）。リリースバイナリは `target/release/veil`。
> - **ライブラリ + バイナリ構成**。mod 宣言・公開 API は [src/lib.rs](../../src/lib.rs)、サーバ起動配線は
>   [src/entry.rs](../../src/entry.rs)（`veil::run()`）、[src/main.rs](../../src/main.rs) は `veil::run()` を呼ぶだけ。
> - 設定は TOML（`serde`）。全キーのリファレンスは [examples/config.toml](../../examples/config.toml)（`src/config/` と同期。設定の型は `src/config/mod.rs`）。

設計哲学:

> **Rust の安全性を土台に、Linux カーネル（io_uring、kTLS、seccomp、Landlock、ソケット/CBPF）とユーザー空間を
> 噛み合わせ、HTTP/1.1・2・3 のデータプレーンを tokio/monoio なしで高スループット化・ゼロコピー化する。
> io_uring は `src/runtime/` の独自実装（libc + bytes のみ）で直接操作する。開発効率を度外視して最大限の性能を
> 目指し、かつ運用で効く動的設定・観測・拡張（Proxy-Wasm）まで載せる。**
>
> 変更・レビューでは個別機能だけでなく **ここに反しないか** を意識する。

ホットパス絶対規則:

> データプレーン（接続受理〜リクエスト/レスポンス転送〜TLS/HTTP/2/HTTP/3/WASM〜バックエンド I/O。
> 1 リクエスト / 1 コネクションあたり実行される全コード）では次を守る。
>
> - **同期処理（ブロッキング呼び出し）禁止。** I/O・待機・syscall は `src/runtime/` の非同期 API（`.await`）で行う。
>   `std::net`・ブロッキング `read/write/connect`・同期 DNS・`block_on`・`std::thread::sleep`・同期ロック待ちを置かない。
>   対応する io_uring オペコードが無いブロッキング処理は `src/runtime/offload.rs` の `offload()` へ退避する
>   （**新規 io_uring オペコードを増やしてセキュリティサーフェスを広げない**）。WASM 等の CPU バウンド処理も協調的に yield する。
> - **アロケーション禁止（性能上必要な場合を除く）。** リクエストごとの `Vec`/`String`/`HashMap`/`Box`、
>   `to_vec()`/`to_string()`/ディープ `clone()`/`format!`/`collect()` を増やさない。
> - **ゼロコピー徹底。** `Bytes`/`BytesMut`、`src/pool.rs` のスレッドローカルプール、`splice(2)`/`sendfile(2)` を使う。
> - **リクエストごとのログを `info!` 以上で出さない**（既定レベルで毎リクエスト出力される。必要なら `debug!`）。
> - **難易度や保守性を理由に妥協しない。** 満たせない設計なら設計自体をやり直す。
> - 変更のたびに「これはホットパスか？」を自問する。

## ディレクトリ構成の補足（チケット番号・vendoring の版）

`AGENTS.md` の `## ディレクトリ構成` の表には、チケット番号と依存のバージョン番号を書かない。憲章にする前の表に
あったそれらは、ここに置く（vendoring の版を上げたら、この表を直す）。

| パス | 役割 |
|------|------|
| `src/tls_writev.rs` | rustls 暗号文の `writev(2)` 直接送出（F-150） |
| `src/veil_alloc/` | veil 専用アロケータ（F-183、`veil-alloc`）。`src/alloc_tune.rs` はアイドル時回収 |
| `src/proxy/` | HTTP/1.1・HTTP/2 の接続・要求処理・上流への転送（F-233 で機能ごとのファイルに分割。子は `use super::*`） |
| `src/config/` | 設定の型・読み込み・検証・TLS・LB・Backend（F-233 で分割） |
| `src/http3_server/` | HTTP/3 のサーバ（メインループ・バッファ経路のタスク・ストリーミング。F-233 で分割） |
| `third_party/wasmtime/` | wasmtime 36.0.24（LTS）の vendoring（B-55 / B-79 / B-155 / B-157 / B-263 / B-479 / B-528。`profiling` は外した。B-158） |
| `third_party/quiche/` | quiche 0.24.9 の vendoring（F-172、STREAM フレーム coalescing） |
| `third_party/quinn-udp/` | テスト用 HTTP/3 クライアントの quinn-udp 0.5.16 の vendoring（NetBSD/aarch64 の CMSG アラインメント。B-62/F-176/B-400） |
