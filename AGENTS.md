# AGENTS.md — Veil (veil-proxy)

AI エージェントおよびコントリビュータ向けの **不変の憲章**。ここには変わらない原則だけを置く。個別の設計制約・不変条件・
作業規約・ビルドとテスト・計測の原則は [docs/dev/](docs/dev/README.md) にある。作業の前に、そこの作業規約（どの作業でも）と、
触る領域の文書を必ず読む。

## 本ファイルの編集禁止ルール（厳守）

- **`AGENTS.md` の変更は許可しない。** 人もエージェントも、作業の一部としてこのファイルを書き換えない。
- **唯一の例外**: リポジトリのディレクトリ構成が変わったときに限り、末尾の `## ディレクトリ構成` の章だけを最小限に
  直してよい（チケット番号・依存のバージョン番号は書かない）。
- 今後の設計制約・不変条件・バグの再発防止の規則・作業規約・テストと計測の知見は、**すべて
  [docs/dev/](docs/dev/README.md) 配下へ追記する**（どの文書へ書くかは `docs/dev/README.md` にある）。
- この規則は CI が検査する（`## ディレクトリ構成` より前を 1 文字でも変えると失敗する）。憲章そのものの改定は、作業の中では
  行わない（リポジトリの所有者が明示的に承認したときに限る）。

## プロジェクト最小前提

- クレート名 `veil`（ディレクトリ名 `veil-proxy`）。リリースバイナリは `target/release/veil`。
- **ライブラリ + バイナリ構成**。サーバの起動は `veil::run()` で、バイナリはそれを呼ぶだけ（各ファイルの場所は末尾の表）。
- 設定は TOML（`serde`）。全キーのリファレンスは [examples/config.toml](examples/config.toml)（設定の型と同期させる）。

## 核心的設計哲学

**Rust の安全性を土台に、Linux カーネル（io_uring・kTLS・seccomp・Landlock・ソケット/CBPF）とユーザー空間を噛み合わせ、
HTTP/1.1・2・3 のデータプレーンを tokio / monoio なしで作る。io_uring は `src/runtime/` の独自実装（libc + bytes のみ）で
直接操作する。** 次の 3 本柱を、この順に優先する。変更・レビューでは、個別の機能だけでなく **ここに反しないか** を意識する。

1. **保守性より最大の性能を最優先する。** DRY・コードの共通化・抽象化の美しさ・実装の容易さのために、性能を
   **1% でも妥協しない**。可読性・保守性を犠牲にしてでも、ハードウェアとカーネルの性能を極限まで引き出す
   （速くなるなら重複を許し、専用の経路を書き、難しい実装を選ぶ。開発効率は度外視する）。
2. **性能の本質は、徹底したゼロコピーと、不要なロック・同期の排除にある。** カーネルとユーザー空間の間・プロトコル層の間・
   上流から下流への中継まで、メモリコピーと再アロケーションを排する。Thread-per-Core・スレッドローカルで完結する状態・
   ロックフリーの構造で、ワーカースレッド間のロック競合を完全に排除する。
3. **その土台の上で、セキュリティと運用性（実用性）を両立する。** 最高性能を損なわずに、OS ネイティブの多層防御
   （seccomp / Landlock / Capsicum / pledge / Seatbelt）、無停止リロード、可観測性（メトリクス・非同期ログ）、
   拡張性（Proxy-Wasm）を組み込む。使わない機能の費用は要求の経路に載せず、使う機能の費用は測って最小にする。

## ホットパス絶対規則（最優先・例外なし）

データプレーン（接続受理〜リクエスト/レスポンス転送〜TLS/HTTP/2/HTTP/3/WASM〜バックエンド I/O。
1 リクエスト / 1 コネクションあたり実行される全コード）では次を守る。

- **同期処理（ブロッキング呼び出し）禁止。** I/O・待機・syscall は `src/runtime/` の非同期 API（`.await`）で行う。
  `std::net`・ブロッキング `read/write/connect`・同期 DNS・`block_on`・`std::thread::sleep`・同期ロック待ちを置かない。
  対応する io_uring オペコードが無いブロッキング処理は `src/runtime/` の `offload()` へ退避する
  （**新規 io_uring オペコードを増やしてセキュリティサーフェスを広げない**）。WASM 等の CPU バウンド処理も協調的に yield する。
- **アロケーション禁止（性能上必要な場合を除く）。** リクエストごとの `Vec`/`String`/`HashMap`/`Box`、
  `to_vec()`/`to_string()`/ディープ `clone()`/`format!`/`collect()` を増やさない。
- **ゼロコピー徹底。** `Bytes`/`BytesMut`、スレッドローカルのバッファプール、`splice(2)`/`sendfile(2)` を使う。
- **不要なロック・スレッド間の競合の禁止。** `Mutex`/`RwLock`・ワーカー間で共有する書き込み（共有のアトミック・共有の `Arc` の
  複製と破棄）を、要求の経路に足さない。状態はワーカーのスレッドローカルで完結させ、プロセス全体で 1 つでなければ成り立たない
  ものだけを、ロックでなくアトミックで共有する。
- **リクエストごとのログを `info!` 以上で出さない**（既定レベルで毎リクエスト出力される。必要なら `debug!`）。
- **難易度や保守性を理由に妥協しない。** 満たせない設計なら設計自体をやり直す。
- 変更のたびに「これはホットパスか？」を自問する。

## 基本境界ガードレール

1. **`tokio` / `monoio` 非依存。** データプレーンは `src/runtime/` の独自ランタイムだけで動かす（テスト・クライアント用途は別）。
2. **Linux の io_uring を最優先し、reactor で移植性を保つ。** reactor（epoll / kqueue / WSAPoll）や他 OS への対応で、
   io_uring の経路のロジックと性能を劣化させない。
3. **セキュリティサーフェスを広げない。** 新規の io_uring オペコードを足さない。検証なしの `unsafe` を足さない
   （広げるときは不変条件をコメントに明示する）。
4. **feature の契約を保つ。** `default` の内容を崩さず、無効な feature・各 OS 向けの feature セットでもコンパイルできる状態を保つ。

## エージェント運用の原則

AI エージェントへ作業を分けるときは、独立したレビュー・検証・実機と VM での試験の水準を落とさずに、消費を抑える。

- **モデルと推論の強さは段階ごとに配る。** 上位のモデル・高い推論は、難しい設計判断と、高難度のコード（`unsafe`・並行性・
  OS 固有の非同期 I/O・セキュリティの境界）の実装と最初のレビューの要の観点に限る。定型の修正・依存の更新・試験の実行と監視・
  網羅の点検・定義や行番号の照合が主の検証は、軽いモデルと低めの推論で行う。
- **長い待ちを、大きな文脈を持つ実装のエージェントにさせない。** 実装のエージェントはコミットとジョブの投入（または投入の手順の
  引き継ぎ）で終える。数分を超える外部のジョブ（遠隔の検証・VM のビルドと試験）の待ちと結果の回収は、スクリプトか、新しく
  起こす短命で軽いエージェントに分ける。
- **1 単位で完結させる。** 1 体のエージェントに複数のチケット・複数の修正の巡を詰めて長生きさせない。小さな単位ごとにコミットと
  簡潔な完了報告で終え、次の単位は新しいエージェントで始める。
- **確認はまとめ、見張りをターンの繰り返しでしない。** 状態・差分・検索・複数の試験などの確認のコマンドは 1 回の実行にまとめる。
- **レビューは収束させる。** 最初のレビューは複数の観点を並べてよい（定型の観点は軽いモデルで）。2 回目以降は、前回の指摘の
  修正の確認と副作用の点検に絞った 1 観点とし、止めるべき指摘が無くなった時点で終える。
- **同時に動かす数を絞り、文脈を畳む。** 同時に動かすエージェント・ワークフローは原則 2 体程度まで。大きな区切りごとに親の
  セッションの文脈を圧縮し、不要な過去を持ち越さない。

## 詳細ドキュメント参照先

- [docs/dev/](docs/dev/README.md) — 開発者向けの設計制約・不変条件・作業規約・ビルドとテスト・計測の原則（**追記先はここ**）
- [docs/guide/](docs/guide/README.md)・[README.md](README.md) — 利用者向けの説明（日本語は [docs/guide/ja/](docs/guide/ja/README.md)）
- [examples/config.toml](examples/config.toml) — 設定の全キーのリファレンス。フィーチャー定義は [Cargo.toml](Cargo.toml) の `[features]`
- [docs/perf/](docs/perf/README.md)・[tools/perf/](tools/perf/README.md) — 最新の計測結果と、計測の手順・ハーネス
- [docs/backlog/](docs/backlog/backlog.md) — 機能・バグのチケット（各規則の背景の一次資料）
- [docs/history/](docs/history/README.md) — 経緯と教訓のアーカイブ（過去の AGENTS.md 全文）

## ディレクトリ構成

| パス | 役割 |
|------|------|
| `src/main.rs` / `src/lib.rs` / `src/entry.rs` | エントリ（`veil::run()` を呼ぶだけ）/ クレートルート・mod 宣言・公開 API / サーバ起動配線（`veil::run()`） |
| `src/runtime/` | 独自ランタイム。共有（buf/io/`offload.rs` の `offload()`）+ `uring/`（io_uring）+ `reactor/`（epoll/kqueue/WSAPoll） |
| `src/pool.rs` | スレッドローカルのバッファプール・上流の接続プール |
| `src/tls_writev.rs` | rustls 暗号文の `writev(2)` 直接送出 |
| `src/veil_alloc/` | veil 専用アロケータ（`veil-alloc`）。`src/alloc_tune.rs` はアイドル時回収 |
| `src/proxy/` | HTTP/1.1・HTTP/2 の接続・要求処理・上流への転送（機能ごとのファイル。子は `use super::*`） |
| `src/config/` | 設定の型（`mod.rs`）・読み込み・検証・TLS・LB・Backend |
| `src/http3_server/` | HTTP/3 のサーバ（メインループ・バッファ経路のタスク・ストリーミング） |
| `src/http2/`、`src/l4/`、`src/mesh/` | HTTP/2 の多重化・接続処理（フレーム・HPACK・上流の多重化接続）、L4 のストリームプロキシ（TCP・UDP）、サービスメッシュのデータプレーン |
| `src/cache/`、`src/wasm/`、`src/api/` | 静的配信・キャッシュ、Proxy-Wasm のランタイム、API サーバのライブラリ（`veil::api`） |
| `src/wasm_plugin_config.rs` | Proxy-Wasm プラグイン設定（`wasm` feature 非依存で常にコンパイル） |
| `crates/` | 付属のクレートとパッケージ（マクロ・ビルド補助・C の API・Python の束縛とキット・tokio 互換のシムなど） |
| `proto/` | gRPC の定義（制御プレーンの配信など） |
| `tests/`、`benches/`、`fuzz/` | 単体以外のテスト・E2E（`tests/e2e_tests/`）・ベンチ・ファジングのターゲット |
| `examples/`、`examples/config.toml` | サンプル群（API・コンテナ・Grafana・Wasm フィルタ）、設定リファレンス（全キー網羅） |
| `docs/dev/` | 開発者向けの設計制約・不変条件・作業規約・ビルドとテスト・計測の原則（追記先） |
| `docs/guide/`、`docs/readme/` | 利用者向けガイド（英語、`ja/` に日本語）、日本語 README |
| `docs/history/`、`docs/perf/` | 過去の AGENTS.md 全文など経緯と教訓のアーカイブ、最新のベンチマーク結果 |
| `docs/backlog/`、`docs/releases/` | 機能・バグチケット（親は `backlog.md`）、リリースノートの本文（版ごとに 1 ファイル） |
| `docs/artifacts/` | AI 成果物・一時ファイル（git 管理外） |
| `third_party/wasmtime/`、`third_party/quiche/`、`third_party/quinn-udp/`、`third_party/swagger-ui-dist/` | vendoring: wasmtime（LTS）、quiche（STREAM フレームの詰め合わせなど）、テスト用 HTTP/3 クライアントの quinn-udp（NetBSD/aarch64 の CMSG アラインメント）、API のライブラリが同梱する Swagger UI の配布物 |
| `docker/` | コンテナイメージ・Windows/macOS クロスビルド用 Dockerfile・共有アセット |
| `packaging/` | 配布物のビルド（[packaging/README.md](packaging/README.md)） |
| `deploy/`、`contrib/` | Kubernetes・Helm の配置の定義、systemd のユニットなど周辺の設定 |
| `tools/perf/` | nginx 比較の性能計測ハーネス、API 経路の交互 A/B（`api_ab.py`・`veil-load/`・`api-app/`） |
| `tools/container_security/` | ファジング・カオス・h2spec/h3spec・セキュリティスキャン |
| `tools/qemu/` | BSD / Linux aarch64 の VM でのビルド・E2E（[tools/qemu/README.md](tools/qemu/README.md)） |
| `tools/lint/`、`tools/release/` | 文書・メッセージ・憲章の lint 検査、リリース・配布の補助 |
