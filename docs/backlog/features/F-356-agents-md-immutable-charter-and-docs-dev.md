# F-356: AGENTS.md を書き換えない憲章に縮め、制約・規約を docs/dev/ へ移す（編集の検査つき）

**状態: 実装済み（2026-12-09、docs/v0120-agents-charter）**

## 背景

- `AGENTS.md` は 427 行の規則集に育っていた。作業のたびに制約・教訓・実測値が追記され、設計の芯（何を目指し、何を絶対に破らないか）が
  細かい不変条件に埋もれた。エージェントが毎回全文を読み込むため、費用も読み落としも増えた。
- 追記が続く限り、同じファイルが「変わらない約束」と「変わり続ける作業メモ」を兼ねてしまい、どちらも読みにくい。

## 内容

### 憲章（`AGENTS.md`）

- 107 行（`## ディレクトリ構成` より前の憲章の部分が 75 行、表の章が 32 行）。章は次の 7 つ。
  1. 本ファイルの編集禁止ルール（厳守）
  2. プロジェクト最小前提（3 項目）
  3. 核心的設計哲学（3 本柱: 保守性より最大の性能 / ゼロコピーと不要なロック・同期の排除 / その上でのセキュリティと運用性）
  4. ホットパス絶対規則（同期処理の禁止・確保の禁止・ゼロコピー・不要なロックとスレッド間の競合の禁止・要求ごとのログの禁止・
     妥協の禁止。見出しの文字は以前のまま）
  5. 基本境界ガードレール（tokio / monoio 非依存・io_uring 最優先と reactor の移植性・セキュリティサーフェスを広げない・
     feature の契約、の 4 点）
  6. 詳細ドキュメント参照先（`docs/dev/`・`docs/guide/`・`examples/config.toml`・`docs/perf/`・`tools/perf/`・`docs/backlog/`・`docs/history/`）
  7. ディレクトリ構成（唯一、書き換えてよい章。以前の表からチケット番号と依存の版を外し、`crates/`・`proto/`・`fuzz/`・
     `deploy/`・`contrib/`・`docs/dev/`・`docs/releases/`・`src/pool.rs`、主なディレクトリの `src/http2/`・`src/l4/`・
     `src/mesh/`・`src/cache/`・`src/wasm/`・`src/api/`・`tools/lint/`・`tools/release/`・`examples/` を足した）
- `AGENTS.md` は書き換えない。例外は `## ディレクトリ構成` の章だけで、リポジトリのディレクトリ構成が変わったときに限って
  最小限に直す（チケット番号・依存のバージョン番号は書かない）。
- 憲章の部分は、ファイルの場所が変わっても書き換えずに済むよう、ファイル単位のパスを持たない（`src/lib.rs`・`src/entry.rs`・
  `src/main.rs`・`src/config/mod.rs`・`src/runtime/offload.rs`・`src/pool.rs` は表に書く）。憲章がリンクする文書
  （`docs/dev/README.md`・`docs/guide/README.md`・`docs/guide/ja/README.md`・`README.md`・`examples/config.toml`・`Cargo.toml`・
  `docs/perf/README.md`・`tools/perf/README.md`・`docs/backlog/backlog.md`・`docs/history/README.md`）を動かす・名前を変えるのは、
  憲章の改定になる。
- 以前の文面から変えたところ: ホットパス絶対規則に「不要なロック・スレッド間の競合の禁止」を足した（設計制約の各所にあった
  規則を憲章の項目にした）。設計哲学は 1 つの段落から 3 本柱にした。以前の文面は `docs/history/AGENTS-archive-2026-12.md` に
  在る（現役の入口の `docs/dev/` には、古い文面を並べない。読み違えて引用する元になる）。

### 詳細（`docs/dev/`）

- 以前の `AGENTS.md` の設計制約・不変条件・作業規約・ビルドとテスト・計測の原則を、本文を変えずに移した（見出しの段と相対リンクだけ
  直した）。
  - `docs/dev/README.md`: 文書の一覧・追記の運用・背景の資料（チケットと、2 つのアーカイブへの案内）・ディレクトリ構成の
    補足（以前の表にあったチケット番号と vendoring の版。版を上げたらここを直す）
  - `docs/dev/runtime-and-platforms.md`: ランタイム・プラットフォーム / reactor 固有 / リスナー・ワーカー / アロケータ・メモリ
  - `docs/dev/protocols-and-proxy.md`: TLS・暗号 / HTTP/1.1・HTTP/2・HTTP/3・静的配信・プロキシ / プロトコル準拠・vendoring の差分
  - `docs/dev/security-and-ops.md`: サンドボックス・脆弱性検査 / API ライブラリ・制御プレーン / 配布
  - `docs/dev/workflow-and-testing.md`: 行動指針 / コーディング規約 / 作業フロー / 禁止事項 / ビルド・テスト / 計測の原則（交互 A/B）
- 節の単位で移した。例外は 2 つ: 以前の「プロトコル準拠・サンドボックス」の節は、プロトコル準拠の 3 項目を
  `protocols-and-proxy.md`、サンドボックスと検査の 5 項目を `security-and-ops.md` に分けた。以前の「HTTP/2・HTTP/3・静的配信・
  プロキシ」の節にあった、プロトコルによらない実行器の規則（io_uring の提出・取り消し・タイマー、複数の I/O Future の待ち方）は
  `runtime-and-platforms.md` の「ランタイム・プラットフォーム」の末尾へ移した。
- 以前の全文は `docs/history/AGENTS-archive-2026-12.md` に残した（`docs/history/README.md` に行を足した）。
- `.gitignore` に `!docs/dev` を足した。

### 編集の検査

- `tools/lint/check-agents-md.py`（Python の標準ライブラリだけ。git の履歴を見ないので、浅い checkout でも動く）:
  1. `## ディレクトリ構成` の見出しの行がちょうど 1 つある
  2. 見出しより前（憲章の部分）を正規化（改行を LF に・行末の空白と末尾の空行を落とす）した SHA-256 が、台本の中の定数
     `FROZEN_SHA256` と一致する
  3. ディレクトリ構成の章: チケット番号・版番号が無い（全角・別の字のダッシュは半角にそろえてから見る）、表が 1 つ在る
     （見出しの行・区切りの行・1 行以上のデータの行。どの行も `| … | … |` のちょうど 2 列で、行末は `|`）、表の 1 列目は
     バッククォートのパスだけで、どれもリポジトリに在る（git が追跡しない `docs/artifacts/` は無くてよい）、表 1 つと空行の
     他に何も無い
  4. `AGENTS.md` と、`docs/dev/` の下（サブディレクトリも含む）の `*.md` の相対リンクの先が在る
- `tools/lint/test_check_agents_md.py`: 単体テスト 51 件（憲章そのまま＋ディレクトリ構成だけの編集は通る・憲章の 1 文字の変更は
  落ちる・見出しの欠落と重複は落ちる・ディレクトリ構成へのチケット番号と版番号の混入は落ちる・リンク切れは落ちる・無いパスは
  落ちる・表の形に見せた文章は落ちる・空の章と、見出しの行だけでデータの行の無い表は落ちる・1 列だけの行は落ちる・
  `docs/dev/` の下のサブディレクトリの文書のリンク切れは落ちる、ほか。実際のリポジトリが通ることも確かめる）。新しく足した
  検査は、検査の側を 1 つずつ外した写しで、対応する試験が落ちることを確かめた。
- `.github/workflows/ci.yml` の `messages` のジョブで、`check-user-docs.py` の次に 2 つとも回す。
- 検査は、うっかりの書き換えを止める仕掛けで、権限の仕組みではない（定数は同じリポジトリにある）。失敗の文には、書き換える
  ハッシュの値を出さない。表の 2 列目（役割）の文の中身は機械では見ない（規則を書き込んでいないかはレビューで見る）。

### 参照の更新

- `AGENTS.md` から `docs/dev/` へ移った規則を指していた箇所を直した: `tools/container_security/README.md`・`tools/perf/README.md`・
  `tools/perf/bsd/run_perf_bsd.sh`・`tools/perf/h3load/Cargo.toml`・`tools/perf/h3load/src/main.rs`・`tools/k8s/linkerd-bench.sh`・
  `tools/k8s/mesh-bench.sh`・`.cargo/audit.toml`・`.semgrep/veil-rules.yml`・`.github/workflows/ci.yml`（コメント）・
  `docs/perf/README.md`・`docs/backlog/backlog.md` の「メタ」・`tests/load/README.md`・`src/system.rs`・`src/cache/resolve.rs`・
  `src/cache/mod.rs`（Rust はコメントだけ）・`README.md`・`docs/readme/README.ja.md`・`docs/guide/README.md`・
  `docs/guide/ja/README.md`・`docs/history/README.md`。
- 設計哲学・ホットパス絶対規則・基本境界ガードレール・ディレクトリ構成を指す参照（`clippy.toml` など）は、そのまま `AGENTS.md` を指す。
- 以前の `AGENTS.md` の言い回しを引いているもの（`Cargo.toml` の「Linux 経路は不変」、`src/http3_server/mod.rs`、
  `tools/perf/h2c_proxy_lab.sh`、`tools/perf/alloc_measure_h1.sh`）と、`docs/backlog/` のチケットの中の参照は、そのままにした。

## 運用

- 新しい設計制約・不変条件・バグの再発防止の規則・作業規約・テストと計測の知見は、`docs/dev/` の合う文書へ書く（書き方は
  `docs/dev/README.md` の「追記の運用」）。`AGENTS.md` には書かない。
- ディレクトリ構成の章だけを直す変更は、ハッシュを変えない。
- 憲章そのものの改定は、作業の中では行わない。リポジトリの所有者が明示的に承認したときに限り、承認を受けた人が `AGENTS.md` を
  直し、`python3 tools/lint/check-agents-md.py --print-hash` の値で `FROZEN_SHA256` を同じ変更で書き換える。

## 確認

- 以前の `AGENTS.md`（427 行）の全部の行を、新しい `AGENTS.md` と `docs/dev/*.md` に対して突き合わせた（リンクの先と見出しの段は
  無視）。
  - 設計制約・行動指針・コーディング規約・作業フロー・禁止事項・ビルドとテスト・計測の原則（以前の 51〜399 行）は、名前を
    変えた・分けた見出し 3 つ（「HTTP/2・HTTP/3・静的配信・プロキシ」「プロトコル準拠・サンドボックス」「計測の原則」）の他は、
    全部の行が同じ文面で `docs/dev/` に在る。
  - 冒頭・プロジェクトの事実・設計哲学・ホットパス絶対規則（以前の 1〜46 行）は、憲章に書き直した形で在る（ファイル単位の
    パスは表へ移した）。以前の文面は `docs/history/AGENTS-archive-2026-12.md` に在る。
  - ディレクトリの表（以前の 400〜427 行）は、パスと役割が新しい表に在り（行をまとめた・書き換えたものが 9 行）、外した
    チケット番号と版は `docs/dev/README.md` の補足の表に在る。
- `python3 tools/lint/test_check_agents_md.py`: 51 件が通る。
- `python3 tools/lint/check-agents-md.py`: 検査 1〜4 とも 0 件（終了コード 0）。
- `python3 tools/lint/check-user-docs.py`: 厳しい検査は全部 0 件（終了コード 0）。
- `python3 tools/lint/check-messages.py`: 終了コード 0。
- `AGENTS.md`・`docs/dev/*.md`・`docs/history/` の 2 つの文書の相対リンク: 切れているもの 0 件。
- 3 つの観点（情報の欠落・検査の堅牢さ・要件との突き合わせ）で見直し、確認できた指摘を直した: 表の形に見せた行で検査 3 を
  すり抜けられた・憲章の部分にファイル単位のパスがあった・直し残した参照・io_uring の実行器の規則の置き場所・どの作業でも読む
  文書の案内。
- 所有者のレビューの指摘を直した（憲章の部分とハッシュは変えていない）: 表を消した章・データの行の無い表・1 列だけの行が
  検査 3 を通っていた、`docs/dev/` の下のサブディレクトリの文書がリンクの検査から漏れていた、表に主なディレクトリが
  足りなかった、`docs/dev/README.md` に憲章にする前の文面をそのまま並べていた（アーカイブへの案内だけにした）。

## 関連

- F-350（CI で残りの試験ターゲットを回す。`AGENTS.md` の「ビルド・テスト」に書いた分は `docs/dev/workflow-and-testing.md` へ移った）
- F-343（利用者向けの文書の検査 `check-user-docs.py`。`docs/guide/` に開発者向けの不変条件を書けない理由）
