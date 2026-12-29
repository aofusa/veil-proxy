# docs/dev — 開発者向けの設計制約・不変条件・作業規約

[AGENTS.md](../../AGENTS.md) は不変の憲章（設計哲学・ホットパス絶対規則・基本境界ガードレール）だけを持ち、変更できない
（`tools/lint/check-agents-md.py` が CI で検査する）。個別の設計制約・不変条件・バグの再発防止の規則・作業規約・
ビルドとテスト・計測の原則は、このディレクトリに置く。**新しい規則や教訓は、`AGENTS.md` ではなくここへ追記する。**

## 文書の一覧

| 文書 | 内容 |
|---|---|
| [runtime-and-platforms.md](runtime-and-platforms.md) | ランタイム・プラットフォーム / reactor 固有 / リスナー・ワーカー / アロケータ・メモリ |
| [protocols-and-proxy.md](protocols-and-proxy.md) | TLS・暗号 / HTTP/1.1・HTTP/2・HTTP/3・静的配信・プロキシ / プロトコル準拠・vendoring の差分 |
| [security-and-ops.md](security-and-ops.md) | サンドボックス・脆弱性検査 / メッシュの安全上の設定 / API ライブラリ・制御プレーン / 配布 |
| [workflow-and-testing.md](workflow-and-testing.md) | 行動指針 / 判断の基準 / コーディング規約 / 作業フロー / 禁止事項 / ビルド・テスト / 計測の原則（交互 A/B） |

作業の前に、触る領域の文書を読む。[workflow-and-testing.md](workflow-and-testing.md) は、領域にかかわらずどの作業でも読む。
変更・レビューでは、憲章と、該当する文書の不変条件の両方に反しないかを確かめる。

領域をまたぐ話題は、規則が複数の文書に分かれている（各文書に、ほかの文書への案内がある）。迷ったら 4 つとも読む。

| 話題 | 読む文書 |
|---|---|
| Proxy-Wasm | runtime-and-platforms（OS ごとのエンジン・gRPC の呼び出しのスレッド）、protocols-and-proxy（各フェーズのエンジン・設定の読み方） |
| OS ごとのセキュリティ機構・サンドボックス | runtime-and-platforms（機構の分岐・capability mode の下の規則）、security-and-ops（seccomp・Landlock・接続ブローカー・検査） |
| TLS | protocols-and-proxy（プロバイダ・送受信）、runtime-and-platforms（セッション再開の共有の状態・乱数生成器の最初の利用） |
| 上流への接続の経路 | protocols-and-proxy（プール・再送・名前解決）、security-and-ops（capability mode の接続ブローカー） |
| io_uring の Future・SQE の提出・タイマー | runtime-and-platforms（中継・静的配信の経路を触るときも） |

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
  いないこと、`## ディレクトリ構成` の章が表 1 つだけ（見出しの行・区切りの行・1 行以上の行。どの行も 2 列）で、
  チケット番号・版番号が無く、1 列目に書いたパスが在ること、`AGENTS.md` とこのディレクトリの下（サブディレクトリも）の
  文書の相対リンクが切れていないことを確かめる（表の 2 列目の文の中身は機械では見ない。規則を書き込んでいないかは
  レビューで見る）。憲章そのものの改定は、リポジトリの所有者が明示的に承認したときだけ行う
  （承認を受けた人が `--print-hash` の値で検査の `FROZEN_SHA256` を書き換える。作業の中で書き換えない）。憲章がリンクする
  文書（`docs/dev/README.md`・`docs/guide/README.md`・`examples/config.toml` など）を動かす・名前を変えるのも、憲章の改定になる。

## 背景の資料

- 各規則の背景（実測値・事故の経緯）は、括弧内のチケット（[docs/backlog/](../backlog/backlog.md)）にある。
- 憲章にする前（2026-12）の AGENTS.md の全文は [docs/history/AGENTS-archive-2026-12.md](../history/AGENTS-archive-2026-12.md)、
  2026-10 に整理する前の全文（各不変条件の実測値・事故の経緯・計測の落とし穴）は
  [docs/history/AGENTS-archive-2026-10.md](../history/AGENTS-archive-2026-10.md) にある。どちらも書かれた時点のままで、
  現役の規則ではない（現役の規則は、憲章とこのディレクトリの文書だけ。古い文面を引用・適用しない）。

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
| `third_party/wasmtime/` | wasmtime 36.0.25（LTS）の vendoring（B-55 / B-79 / B-155 / B-157 / B-263 / B-479 / B-528 / B-692。`profiling` は外した。B-158） |
| `third_party/quiche/` | quiche 0.24.9 の vendoring（F-172、STREAM フレーム coalescing） |
| `third_party/quinn-udp/` | テスト用 HTTP/3 クライアントの quinn-udp 0.5.16 の vendoring（NetBSD/aarch64 の CMSG アラインメント。B-62/F-176/B-400） |
| `third_party/swagger-ui-dist/` | swagger-ui-dist 5.34.0 の配布物（API のライブラリの `/docs` に同梱する。F-264） |
