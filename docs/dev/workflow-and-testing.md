# 作業の進め方・ビルドとテスト・計測

[AGENTS.md](../../AGENTS.md) の憲章（設計哲学・ホットパス絶対規則・基本境界ガードレール）の下で守る、行動指針・判断の基準・コーディング規約・作業フロー・禁止事項・ビルドとテスト・計測の原則。
括弧内はチケット番号で、経緯は `docs/backlog/` の各チケットと [docs/history/](../history/README.md) にある。
新しい規則や教訓は、この文書の合う節へ追記する（書き方は [README.md](README.md) の「追記の運用」）。

## 行動指針

1. 設計哲学・ホットパス規則・設計制約に整合するか確認する。
2. 触るコードの `cfg(feature)`・エラーハンドリング・ftlog・serde 設定型を先に読む。
3. 外部契約（設定キー・CLI・メトリクス名・プロトコル範囲）を変えたら同じ PR で `docs/guide/`（英日）と
   `examples/config.toml` を更新する。README は概要・Quickstart の範囲でのみ更新する。
4. 大きなロジックは専用モジュールへ。`entry.rs` は配線中心。
5. 挙動変更には単体 / 統合 / E2E のいずれかを追加・更新し、`cargo test` で実証する。
6. AI 成果物・調査メモ・ログは **`docs/artifacts/` にのみ** 置く。

（1 の設計哲学・ホットパス絶対規則は [AGENTS.md](../../AGENTS.md)、設計制約はこのディレクトリの各文書。6 に加えて、
`AGENTS.md` は編集しない。新しい規則や教訓は、このディレクトリの文書へ書く。）

## 判断の基準

設計・実装・レビューで案を選ぶ時の基準（リポジトリの所有者の決定。2026-12-24）。憲章の設計哲学とホットパス絶対規則の下で、領域ごとに次を当てる。

1. **Proxy-Wasm**: 拡張性と互換性を優先してよい（Envoy や SDK のフィルタが、そのまま動くこと）。ただし、
   - 隔離・メモリや CPU の上限・権限・認可の判定は、互換性のために弱めない。
   - Wasm を使わない要求に、費用を足さない。
   - wasmtime に手を入れない。今できることを減らさない。
2. **それ以外のすべて**: 性能とセキュリティを最優先にする。Envoy やほかのプロキシと動きを合わせることは、目的にも、採用の理由にもしない。veil だから実現できる、より速く、より安全な設計を選ぶ。
   - セキュリティの境界は、性能のために弱めない。安全な案の中で、最も速いものを選ぶ。
   - RFC などの標準への準拠と、利用者の設定が意味どおりに効くことは守る。
3. **メッシュ**: 制御プレーン（Istio・Linkerd）との通信の形式と、受け取った設定の意味（mTLS・認可・ルート・期限など）は守る。解釈できない安全上の設定を、黙って素通しにしない。
   Envoy の内部の方式や、設定に現れない細かい挙動は、合わせなくてよい。

当て方:

- 案を選ぶ理由（票・コミットの文・コードのコメント・レビュー）は、計測・安全性（試験と独立の見直し）・標準・制御プレーンとの約束・設定の意味のどれかで書く。
  Proxy-Wasm のゲストから見える意味を除いて、「ほかのプロキシがそうしているから」を理由にしない。
- Proxy-Wasm 以外で、ほかのプロキシに合わせることだけが目的の票は、理由を書いて「対応不要」で閉じてよい。安全性・性能・標準・設定の意味に関わる票は閉じない。迷うものは残す。
- 過去に「合わせる」を理由に決めた所は、標準・制御プレーンとの約束・安全性のために必要か、実害が無ければ残す。性能か安全性を損ねていれば、票にして直す（性能は計測で、安全性は試験と独立の見直しで確かめる）。
  理由の書き換えだけの変更や、一括の作り直しはしない。
- 利用者から見える動きが変わるものは、リリースノートと、公開の時の告知の引き継ぎ表（F-339）に書く。

## コーディング規約

- 既存に合わせる（多くは日本語のコメント）。英語への統一リファクタはしない。
- ただし利用者に見える文字列（ログ・エラー・panic・`expect` の文、rustdoc、Python の docstring）は英語で書き、
  チケット番号を入れない（番号はすぐ上の `//`・`#` のコメントへ。`tools/lint/check-messages.py`・`tools/release/check-docs.sh`。F-241/F-242）。
- `cargo fmt`、`cargo clippy`。`#[allow(clippy::…)]` を論拠なく増やさない。**`allow(dead_code)` は禁止**。
- rustdoc の内部リンク（`` [`名前`] ``）は、その場所から名前で届き、リンク元より公開範囲の狭くない項目にだけ張る。`cfg` の
  内側のモジュールの項目を外から指す・公開の項目から非公開の項目を指すと、`RUSTDOCFLAGS="-D warnings" cargo doc` が落ちる
  （CI の `--features full,api`）。届かないものは `` `名前` `` と書く（B-621 の 4 回目）。
- CI の doc の検査（`cargo doc --no-deps --no-default-features --features full,api`）はメッシュの feature を含まない。
  `src/mesh/` の doc コメントを変えたら `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --no-default-features --features
  full,api,mesh-istio,mesh-linkerd` で確かめる（`full` だけでは `api` が無く、`src/lib.rs`・`src/entry.rs` のリンクが届かずに
  落ちる）。角括弧を含む語（`argv[0]` 等）は rustdoc がリンクとして読むので `` ` `` で囲む（F-377 の見直しで、メッシュの
  doc の 2 か所が落ちたまま CI に見えていなかった）。
- [clippy.toml](../../clippy.toml) の `disallowed-methods` がホットパスのブロッキングを検出する。正当な利用（offload 閉包内・
  専用スレッド・起動/リロード・テスト）は理由コメント付きの個別 `#[allow(clippy::disallowed_methods)]` で明示する。
  ファイルを作る・名前を変える・消す同期の操作（`std::fs::{rename, create_dir, create_dir_all, remove_dir_all}`・
  `std::fs::OpenOptions::open`）も対象（F-355。プロキシのキャッシュのディスクの層は、層のスレッドだけがファイルを触る）。
  リストに足すときは、全部の feature 組と OS 別のコード（`cfg(windows)`・`cfg(target_os = "openbsd")` 等。Linux の clippy では
  見えず、夜間の Windows・macOS の clippy や VM で初めて落ちる）の呼び出しを grep で拾い、同じ形で allow する。
- 段に分けて入れる機能の、まだ試験からしか届かないモジュールは、`#[cfg(all(test, …))]` で試験のビルドだけに置く
  （`allow(dead_code)`・使われない公開で警告を消さない。次の段が配線するときに `test` を外す。F-355）。feature に依る
  モジュールならその feature も条件に入れる（`--no-default-features` の clippy だけが落ちる）。
- 依存追加は慎重に。`ftlog` のレベル・頻度は既存に揃える。

## 作業フロー

- 1 タスク = 小粒度（1 PR 1 目的）。feature 変更時は `--no-default-features` と関連 feature の組み合わせで確認する。
- バックログ: 機能は `docs/backlog/features/`、バグは `docs/backlog/bugs/`（1 件 1 md）。追加・ステータス変更時は
  **必ず同じ変更で [docs/backlog/backlog.md](../backlog/backlog.md) も更新する**。
- 設計の形を替えた手直しの巡は、E2E の全部（両バックエンド）が出そろうまで「統合してよい」と読まない（B-901 の 2 巡目: 見直しの止める
  指摘は 0 だったが、E2E の全部が B-616 の退行を見つけた）。
- 見直しの指摘の直しを確かめる 2 回目は、1 回目の見直しの担当を再開して差分だけを見せる（文脈を作り直さない。B-908）。
- 見直しの指摘を直す時、その直しが足した走査・輪の仕事の量も見直しに掛ける（B-950 の 2 巡目: 見出しの解析の作り直しが、
  先頭の空行で二乗になった）。信頼できない相手のデータの解析は、1 回の呼び出しの仕事が届いたバイト数に比例することを、
  解析の回数の単体で縛る。
- 直しが「今できること」を減らしていないかを、直す前の実行の結果と比べて見る（B-959 の 2 巡目: 二重の送信を無くす直しが、
  答えを決めた後の残りの呼び出しを捨てる形になっていた = 3 巡目で、1 回だけ送る形に直した）。
- 担当の枝は、統合の枝がまとめる前のコミットを含み得る。A/B の基準のバイナリと統合の方法（cherry-pick か 3 者のマージか）は、
  `git merge-base` と枝の中身で確かめてから決める。
- 統合の枝を push したら、まず `dev-check.yml` の `command=clippy`（変更に最も関係する feature の組。通常は `features=full`。下の「ビルド・テスト」の 2 段階の項）を 1 本だけ流して緑を見てから、残りを投げる。git が衝突なしで合わせても、片方の枝が型の形を変え、もう片方が古い形のままの行を足していれば、コンパイルで落ちる（p18: B-901 が応答のチャネルの共有状態を `Chan { queue, side }` に変え、F-408 が `self.sh.borrow_mut()` の 2 行を足した。約 30 本の実行が全部コンパイルで落ちた）。両方が変えたファイルは、差分の行だけでなく、合わさった後の前後の行も読む。
- `dev-check.yml` を投げたら、その実行の番号を、結果を読む見張りに必ず入れる（投げただけにしない）。macOS・Windows の失敗は、ランナーが
  取れなかった失敗と本物の失敗を分けて読む。Linux だけで確かめた変更は、macOS・Windows の単体の結果を見るまで「確かめた」と書かない
  （B-948: 1 巡目の Windows の赤に 40 分気づかなかった）。
- 枝の基点が今の積みより古い時は、そのレーンの担当が今の積みを自分の枝へ取り込み、そこで確かめる。統合の担当には、木の一致で積める物だけを
  渡す（難しい衝突を統合で解かない）。
- feature の組の clippy・ビルドの赤は、枝のせいにする前に、基点で同じ組を流して確かめる（B-911 の `http2` だけの赤は基点からの物だった）。

## 禁止事項

- 依頼範囲外のドライブバイリファクタ、無関係ファイルの変更。
- ドキュメントを更新せず挙動・設定だけ変えること。
- 重い依存をデフォルト必須にすること。default を target 別に変えようとすること。
- 検証なしの `unsafe` 拡大、安易な `#[ignore]`（やむを得ない場合は理由を文書化）。
- `docs/artifacts/` 以外への AI 専用成果物の散乱。
- `AGENTS.md` を編集すること（ディレクトリ構成が変わったときの `## ディレクトリ構成` の章の最小限の修正を除く。
  `tools/lint/check-agents-md.py` が検査する）。規則や教訓は、このディレクトリの文書へ書く。

## ビルド・テスト

```bash
cargo build --features full                                        # フル機能
cargo test --lib --bins --test integration_tests --features full   # 単体 + 統合（--lib を忘れると単体 0 件）
./tests/e2e_setup.sh test                                          # E2E（自動セットアップ・クリーンアップ）
VEIL_E2E_FEATURES="full,epoll" ./tests/e2e_setup.sh test           # reactor の E2E
cargo test --test standalone_e2e --features full                   # 自己完結型 E2E（プロセス単位。full,epoll でも回す）
```

- CI（`ci.yml`）は E2E の類を回さない。nightly（`container-security-nightly.yml`）が、E2E（`tests/e2e_setup.sh`）・自己完結型
  E2E の全部（`standalone-e2e`。io_uring と epoll。F-365）・Windows と macOS の単体試験と clippy（F-346）を回す。ライブラリの
  E2E（`tests/api/library_e2e.sh all`）は `bindings.yml`。どのジョブが何を回すかは workflow のファイルで確かめる（ジョブの
  名前から推し量らない。自己完結型 E2E は 2026-12-13 まで `privileged_` の試験しか回っておらず、v0.11.0 から 1 件失敗して
  いたこともある。B-347）。
- 試験の中から別のクレートを cargo でビルドするときは、本体の `.cargo/config.toml` の `[env]`（`AWS_LC_SYS_NO_PREFIX`）が
  そのビルドにも効くことに注意する（cargo は設定を作業ディレクトリから探す。接頭辞なしを求められたクレートは束縛を作り
  直し、`bindgen` の feature が無ければ bindgen の CLI が要る。B-662）。
- main へ入れる前の枝は、同じ検査を GitHub のランナーで回せる（F-364）: `gh workflow run ci.yml --ref <枝>`、
  `gh workflow run container-security-nightly.yml --ref <枝>`（Windows・macOS の単体試験と自己完結型 E2E）、
  `gh workflow run bindings.yml --ref <枝>`。手動の実行は、その枝にある workflow のファイルで走る（手動のトリガーは既定の枝の
  ファイルにも要る）。共有の計測機の列に検証を並べずに済む。
- 途中の確かめ（コンパイルが通るか・足した試験が通るか・新しい試験の 20 回）は、全部のジョブを回さずに `dev-check.yml` で
  1 種類の cargo の呼び出しだけを回す（F-387）: `gh workflow run dev-check.yml --ref <枝> -f command=<test-lib|test-target|clippy|build|doc|quiche-lib>
  -f features=<feature の並び> [-f no_default_features=true] [-f target=<試験ターゲット>] [-f filter='<試験名 …>'] [-f repeat=<1〜50>]`。
  `features=none` は feature を渡さない指定（手動実行は空の入力を既定値の `full` に置き換えるので、空は渡せない）。
  権限は読み取りだけで、キャッシュは main の `ci.yml` の同じ種類のジョブのものを読むだけ（保存しない）。入力は
  `tools/release/dev-check.sh` が検査してから cargo の引数にする（workflow の式をシェルの文へ展開しない。入力を足すときも
  この形を守る）。`ci.yml`・nightly・bindings の全部を回すのは、統合した枝だけにする。reactor に触れた変更は `full,epoll` でも回す。
  macOS・Windows の単体・E2E は `-f os=<macos|windows> -f features=<full-macos|full-windows> -f no_default_features=true` で回す
  （F-393。この 2 つの OS では、feature の語 `full` は断られる）。BSD のゲストと同じ版の clippy は、統合の枝で先に回す（`-f command=clippy -f toolchain=1.96.0`。版が違うと出る
  指摘が違い、ゲスト試験は 1 巡が数時間かかる）。
- `dev-check.yml` の絞り込みの語は、そのビルドで 1 つも当たらないと実行が失敗になる。ランタイムの片方にしか無い試験の名前
  （例: reactor の実行器の `b862_`）を、もう片方のビルド（`features=full`）の絞り込みに入れない。`filter` の語と `features` は、
  前に緑だった実行の行を写し、語が当たる試験がその OS・その target に在るかを `cfg` まで確かめる（Linux だけの E2E の語を
  macOS へ投げた・`doc` を `full` だけで投げて差分の外のリンクで落ちた）。
- `dev-check.yml` は 2 段階で流す。先に、変更に最も関係する feature の組で `command=clippy` を 1 本だけ流す（通常は `full`。reactor の
  経路なら `full,epoll`。メッシュなら `full,mesh-istio,mesh-linkerd`）。通ってから、試験とほかの構成を流す。落ちたら、直して 1 本目から
  やり直す（1 本目が赤のコミットに、ほかの実行を足さない）。コンパイル・clippy・文書の誤りは、どの実行も同じ所で落ちるので、1 本で先に
  見つける（2026-12-22〜24 の通常の枝の失敗 334 回のうち 126 回が同じコミットでの重複で、ログを読めた 104 件の約 36% がコンパイル・
  clippy・文書の誤りだった）。
- 試験を起動する前に、絞り込み（`filter`）の語ごとに、その枝・OS・feature の組に試験が在ることを、`git grep` と `cfg` で確かめる。
  確かめられない語は入れない（同じ 104 件の約 12% が、試験名などの指定の誤りだった）。
- 変異と、修正の前の再現を確かめる probe の枝は、意図した失敗なので、段階分けを必須にしない（絞り込みの語の確かめは行う）。試験の範囲・
  新しい試験の 20 回の繰り返し・独立の見直し・main へ入れる前の門（ci・nightly・bindings・計測・BSD のゲスト）は、この規則で減らさない。
- 実行の結果の問い合わせは、下の「GitHub の API の回数」の項に従う（`gh run list` の 1 回でまとめて、150 秒以上あける）。
- CI の clippy の組に無い feature の組（例: `--no-default-features --features http2`）は、rustc の警告が残っていても見えない（B-895）。
- `src/` の単体の試験から、`tests/` の下のファイルを `include_str!`・`include_bytes!` で読まない。コンテナのイメージの
  ビルドの文脈（`.dockerignore` はホワイトリスト）に `tests/` が無く、イメージの中の `cargo test --lib` がコンパイル
  できなくなる（`ci.yml` では見えず、nightly のコンテナのジョブで初めて落ちる）。治具は実行時に読み、無ければ飛ばす。
  メッシュの feature の単体の試験は、nightly のメッシュの E2E のイメージのビルドでだけコンテナの中で走る（`ci.yml`・dev-check
  では見えない）。`tests/` の治具を `read_dir` などで実行時に読む試験も、無ければ飛ばし、在る事は統合の試験の標的で縛る。
- BSD のゲストの clippy は古い版（いまは 1.96.0）で、GitHub の stable が通す指摘（`nonminimal_bool` など）を断る。統合の枝
  では `dev-check.yml` の `toolchain=1.96.0` で `full`・`full,epoll`・`full,mesh-istio,mesh-linkerd` の 3 組を流す。
  既定で効く lint も版で違う（1.96.0 は `manual_is_multiple_of` を既定で断るが、CI の版は指摘しない）。ゲストの clippy で初めて
  落ちた時は、`#[allow]` を足さず、どの版でも指摘されない形に直す。lint が勧める置き換え先の新しい標準ライブラリの関数は、
  全部のゲストの rustc に在ると確かめるまで使わない（B-1233）。
- macOS のランナーが取れないとき、ジョブは `cancelled`（注釈は "The job was not acquired by Runner of type hosted even
  after multiple attempts"）で、実行は `failure` になる。コードの失敗と区別して、`gh run rerun <番号> --failed` で流し直す。
- `crates/` の下の Rust の単体は、ルートの `cargo test --lib` では走らない。`ci.yml` の `unit + integration` が
  `-p` で名指しして回す（Windows は nightly の `unit (windows)` が `veil-capi-core` だけ）。単体を持つクレートを `crates/` に
  足したら、`ci.yml` の段階の `-p` と結果の行の数、`tools/release/dev-check.sh` の名前の表へ足す（B-814）。
- 手直しの確かめは `dev-check.yml` の `package`（`command=test-lib` と `clippy` だけ）:
  `gh workflow run dev-check.yml --ref <枝> -f command=test-lib -f package=veil-capi-core -f features=none -f filter='b801_'`。
  `features` はそのクレートの feature で、自分の feature を持つのは `veil-proxy-kit` だけ（`features=full`）、ほかは
  `features=none`（既定の `full` のままだと断る）。指定した clippy はそのクレートだけを検査する（`--no-deps`。本体は
  その feature の組でビルドするだけ）。`os=windows` でも `no_default_features` は要らない。
- E2E の偽の相手は、**相手が読む前に、ソケットのバッファより大きい塊を書き切ろうとしない**（途中のバッファの合計は OS で違う。NetBSD の既定は 32 KiB ずつで、Linux・FreeBSD で通る 300 KiB が期限切れになる）。書く側を別スレッドにして、読む側を並行に回す。（B-921）
- 「届いたものを veil が読み終えた後」を作る試験は、socketpair で相手が書き終えた合図を受けた後、veil の側の端の受信の列が
  空になるのを `MSG_PEEK` で待つ（`pool::idle_tls_test_util::wait_until_read`。待つ長さで決めない。B-769）。
- `socketpair(AF_UNIX)` の偽の相手は、バッファが 8 KiB の OS（macOS・BSD）でも成り立つ形にする。相手が大きい塊を書く間に
  veil も書くなら、読み取りを別のスレッドで回す（`upstream_mux` の試験の `B836Pumped`）。veil が先に閉じる筋書きでは、
  相手の書き込みの `EPIPE`・`ECONNRESET` を失敗にしない（B-836）。
- Wasm のエンジンを試験で作るときは、素の `wasmtime::Config`・`Engine::default()` から作って非同期の呼び出し（ファイバー）を
  使わない。`ModuleRegistry::test_engine`（製品と同じ設定）か `build_conformance_test_engine`（ホスト関数だけを見る最小の
  設定。OpenBSD では Pulley と `MAP_STACK` のスタックを入れる）を使う。素の設定のファイバーは、OpenBSD では切り替えた所で
  SIGSEGV になり、単体試験のバイナリごと落ちる（結果の行が出ず、その後ろの試験は 1 本も走らない。B-52・B-634・B-828）。
  守りは 2 つ（B-829）: `clippy.toml` の `disallowed-methods`（`Config::new`）と `tools/lint/check-wasmtime-engine.py`（`Config::default`・`Engine::default` と、clippy の allow の範囲の中・`fuzz/`・独立のクレート・`tools/` も見る）。ファイバーを使わない所は、理由つきのコメント `// wasmtime-plain-engine-ok: <理由>` を同じ行か直前の行に置く（`Config::new` には理由つきの `allow` も要る）。
- BSD のゲストの段の合否は、段の戻り値でなく、集計の行（`ok=`・`bad=`）と `test result` の行の有無で見る。試験のバイナリが
  信号で落ちると `error: test failed, to rerun pass --lib` だけが出る。その時は、終わっていなかった試験（`-- --list` の一覧と、
  結果の出た試験の差）の先頭の数本を `--exact` で 1 本ずつ回すと、数分で特定できる（B-828）。
- BSD のゲストの台本: NetBSD は wasmtime が path 依存なので lint は `--no-deps`（`clippy-nodeps`）で回す。依存ごと lint すると
  `third_party/wasmtime` の指摘で落ち、veil のコードが lint されない。OpenBSD のゲストには clippy が無い。
- 流し続ける E2E は、準備と送信の長さが veil の期限（本文・上流の応答の待ち 30 秒など）と競らないようにする。読み捨てられる
  フレームのように数が要点でないものは、送りながら暗号化して時間で止める。数が要点で先に暗号化するものは、試験の veil の期限を
  長くする（遅いホストは Linux の CI の約 10 倍掛かる。B-879）。
- OpenBSD のゲストで、動いているプロセスに lldb を付けない（付けた所で相手が落ちる）。コアを読むデバッガ（egdb）を試験と
  並べて回さない（ゲストが 10 分以上応答しなくなった）。ゲストへ複数行の台本を `bsd-vm.sh run` の引数で渡さない
  （OpenBSD の ksh が引用を読めない。1 行の base64 にして送り、ゲストの中でファイルに戻して回す）。
  egdb はつながるがスタックは読めない。眠っている場所は `ps -H -o tid,stat,wchan`、接続は `fstat -p` と `netstat -an` で見る（B-823）。
- ゲストを起動した直後（数分）に、待ちの短い E2E を回さない。ゲストの全体が数秒ずつ止まる間に当たると、名前の順で最初に走る試験
  （`admin_reload_tests::b510_…`・`b511_…`。起動の待ち 20 秒・読みの待ち 5 秒）が「veil が起動しない」「読みの時間切れ」で落ちる。
  ビルドの段の後に回すか、起動から数分置く。落ちたら、同じ試験だけを繰り返して（最初の数回だけ落ちて、後は通る形）、ゲストの中の
  0.2 秒ごとの時刻の飛びと突き合わせる（2026-12-23。OpenBSD・p11: 起動の 1 分後に始めた 2 回は 2 本とも失敗、同じ起動の 6 分後からの
  8 回は成功、抜粋の全部は 119 本とも成功。時刻の飛びは 9 分で 147 回 = 普段の 1〜5 回の数十倍。同じ設定を手で起動すると 90 ms で
  待ち受けに入った）。
- 失敗した回の veil のログが空（`veil did not start` の後に 1 行も無い）なら、veil が 1 行も出せないほどゲストが止まっている。veil の側の
  原因（設定の誤り・起動の失敗）なら、ログに誤りの行が残る。
- 秘密が誤りの文・ログに写らないことを確かめる試験では、秘密の代わりの値を `veil-b<票の番号>-marker` の形にする
  （gitleaks の許可に入っている）。`secret = "…"`・`token: …` の形に、それらしい長い値を書くと、nightly の gitleaks が落ちる。
- 試験の中の作り物の PEM（`-----BEGIN … PRIVATE KEY-----`）は、ソースの字面がその形にならないように書く（1 文字を `\x4b` の
  ように逃がす・実行時に組み立てる）。秘密の検査（nightly の gitleaks の private-key の規則）は、次の `KEY--
- 直しで動きが良くなって既存の試験の時間の下限に当たる時は、下限を外すのでなく、新しい動きの上限へ締め直す（B-911 と `b886_` の Early の行）。
- tokio の試験で、いつもデータの在る受信を `select!`・`timeout` と並べる時は、繰り返しの中で `yield_now` する（quinn の読みは協調の予算を
  使わないので、1 回の poll の中で回り続け、期限もほかの枝も動かない。ジョブが 20 分止まった。F-408）。
- 1 つの実行の中の 50 回は同じ機械なので、機械による偏りの在る赤は「50 回緑」では否定できない。1 つの試験の中で 2 つの版を交互に回して比べる
  （F-408）。

---` までを行を
  またいで 1 つの当たりにするので、短い作り物でも拾う（2026-12-22 に nightly が落ちた）。
- `src/` の下の素の `#[allow(dead_code)]` は、試験の中でも semgrep の独自の規則（`.semgrep/veil-rules.yml`）が断る。
  `ci.yml` では見えず、nightly の `run.sh` で初めて落ちる。push の前に `grep -rn '^\s*#\[allow(dead_code)\]' src/` で確かめる。
- `third_party/quiche` を直したら lib の試験を回す（`dev-check.yml` の `command=quiche-lib`。`filter`・`repeat` が効く。中身は
  `tools/release/quiche-lib-test.sh` で、`ci.yml`・nightly の `quiche-lib` と同じ）。ルートの `cargo test` は quiche の試験を
  ビルドしない。落ちる試験を `#[ignore]` で黙らせない（外すなら理由を `#[ignore = "..."]` に書き、チケットを起こす）。
  quiche の版を上げるときは台本の版と SHA-256 も書き直す（`third_party/quiche/README.veil.md` の追従手順）。
  `quiche-lib` のジョブと dev-check の `command=quiche-lib` は rust-cache を使わない（リポジトリの Actions のキャッシュが
  上限の 10 GB に近く、足すと main のほかのジョブのキャッシュが追い出される。無しでも全体 1 分半ほど）。新しいジョブに
  キャッシュを足す前に使用量を見る（B-742）。
- メッシュのデータプレーン（`src/mesh/`・Proxy-Wasm のメッシュの側・`docker/Dockerfile.mesh-*`・`tools/k8s/` の台本）に触る
  変更は、main へ入れる前に kind の上の E2E を回す（F-376）:
  `gh workflow run container-security-nightly.yml --ref <枝> -f run_mesh_e2e=true`。`mesh-e2e` のジョブが、musl の
  `mesh-istio,mesh-linkerd,epoll,wasm` のイメージ（この feature の組の単体テストも Dockerfile の中で回る）からサイドカーの
  イメージを作り、Istio と Linkerd のそれぞれで、サイドカーを全部 veil にした台本の全部と、本家と混ぜた smoke を流す
  （`tools/k8s/ci-mesh-e2e.sh <istio|linkerd>`。手元でも同じ台本で回せる）。単体テストと xDS のフィクスチャ（`ci.yml` の
  `mesh`）だけでは、本物の istiod・Linkerd の制御プレーン・注入された Pod の中での動きは確かめられない。週次でも回る。
- メッシュの制御プレーンの設定の控えは `tests/fixtures/{istio,linkerd}/`。取り直しはこの端末でなく nightly で取る:
  `gh workflow run container-security-nightly.yml --ref <枝> -f run_mesh_e2e=true -f record_mesh_fixtures=true`。成果物
  `mesh-fixtures-istio`・`mesh-fixtures-linkerd` は新しい空のディレクトリへ落とし、信頼しないデータとして扱う（読むだけ）。秘密を
  確かめてから `.pb` だけを入れる。2 MiB を超える時は、中身が同じ応答を先に削る。`src/` の単体の試験が `tests/` の治具を読む時は、
  無ければ飛ばし、在る事は統合の試験で固定する。
- メッシュの E2E の台本で、設定を当てた直後の確かめは、反映の前でも偶然通る形にしない（宛先が v1・v2 の両方にある時の 1 本の
  確かめ、複数の資源の一部だけが反映された状態でも通る確かめ）。性質そのもの（全部の本数・関係する全員の結果・経由地の記録）で
  収束を待ち、その後に（または同じ回の値で）判定する。期待の値・本数は緩めない。失敗の文には最後の回の内訳を入れる（B-848）。
- GitHub のワークフローの段階で apt のパッケージを入れるときは、`tools/release/apt-install.sh [-q] <package>...` を使う
  （update を 3 回まで試し、update だけが失敗したら警告を出して install へ進む）。素の `apt-get update && apt-get install` は
  書かない。ランナーの第三者の apt ソース（packages.microsoft.com）が数分間 403 を返すと update が失敗し、必要なパッケージが
  Ubuntu のアーカイブだけから来ても段階が落ちるため（B-689）。

- Dockerfile に固定していない `# syntax=` を書かない（ビルドのたびに Docker Hub から引く。要るときはダイジェストで固定する。B-953）。
- python の単体（`test_*.py`）を足したら、CI の段にも足す（足しただけでは走らない。F-423）。
- 確保の回数の断言（`alloc-stats`）は nightly の `unit (alloc-stats)` が 1 スレッドで回す。プロセス全体の数え
  （`alloc_stats::snapshot`）を使う断言は、並べて走る試験の確保が混ざる（F-422）。
- `http2` / `grpc` 系 feature が無いとコンパイルできない箇所がある。テストは十分な feature（`full`）で行う。
- feature に依る単体テスト（その feature が無いと期待と合わない・組めない試験）には、その `#[cfg(feature = "…")]` を付ける。
  無いビルドの動きは `#[cfg(not(feature = "…"))]` の試験で確かめる。CI の単体テストは `full`（と各 OS の feature セット）が
  中心で、`full` 外は `feature-sets` のジョブが `http2`・`handler,http3` で回すだけ（B-625）なので、feature の前提のある試験を足したり変えたりしたら、`cargo test --lib --no-default-features`・
  `cargo test --lib --no-default-features --features http2`・`cargo test --lib --no-default-features --features http2,http3` も回す
  （B-607。依存をビルド済みの target なら 3 つで 1 分ほど。平文のリスナーは `http2` が要るので、平文のリスナーで設定を組む試験にも
  `http2` の `cfg` が要る。`cfg` で使われなくなる助け・定数にも同じ `cfg` を付ける〈`--no-default-features` の clippy が dead code で落ちる〉）。
- `cfg(test)` の共有の試験用モジュールは、**使う側のモジュールと同じ feature の条件**で囲む（上位の feature〈`api`〉でなく、
  モジュールを有効にする feature〈`handler`〉で）。feature に関わる試験を足したら、ci の `unit (feature sets outside full)` の組
  （`http2`・`handler,http3`）も回す（B-775）。
- `HeadLocal`（`wasm` の無いビルドでは `Infallible`）のように feature で中身の変わる型のフィールドは、`cfg` の外の呼び出し側で
  読まない。要る値は、その型を受け取る関数の戻り値で返す（B-736: `full` では通り、既定の feature と
  `--no-default-features` のビルドだけが E0609 で落ちた）。
- `cfg(all(test, not(feature = "…")))` の試験、または `full` に入っていない feature（`handler`・`handler-pool` など）の下の試験は、
  それを走らせる CI のジョブを**同じ変更で足す**（足さないと、コンパイルされても走らない。B-625）。名前で絞って回すジョブは、
  走った試験が 0 件のまま緑にならないよう `grep -Eq 'test result: ok\. [1-9][0-9]* passed'` で確かめる。
- kTLS の場合を回す自己完結型 E2E（`b520`・B-626 の見直しの kTLS の待ち受け）は、飛ばす判定を `tests/standalone/mod.rs` の
  `ktls_case_runs()` 1 つに集める。Linux の `ktls` の feature があり、カーネルの `tcp_available_ulp` に `tls` が無いときは既定で
  飛ばすが、`VEIL_E2E_REQUIRE_KTLS=1` のときは panic で失敗させる。CI は `sudo modprobe tls` で読み込んでからこの変数を立てて回し、
  kTLS の場合が黙って飛ばされたまま緑にならないようにする（`VEIL_E2E_REQUIRE_ROOT` と同じ形。B-694）。新しい kTLS の場合は
  ULP を自前で読まずにこの関数を通す。
- **締切・期限を試す単体試験は実時間に頼らない。** BSD の VM（Pulley のインタープリタ）で単体の全部を並列に回すと、Linux で数 ms の
  段が数秒〜数十秒かかり、時間の窓が正しい理由で過ぎて、別の退行として失敗する。Proxy-Wasm のエポックは試験のビルドだけ
  専用スレッドを止められる（`metering::Ticker::hold`。B-680）。止められないものは、かかった時間を測り、窓を超えた回は見える
  注記で終える（黙って通さない）。
- 実時間の上限（`max_execution_time_ms` など）を持つ試験で、上限に掛かるまでの区間や譲りの最小の回数を前提にしない（`clock` の譲りは
  専用スレッドがエポックを進めた時だけ起きる）。上限は十分に長くし、要る回数に達したら試験の側で止める。止まりの再現は、試験の
  スレッドの眠りでなく、エポックを止める（`Ticker::hold`。CPU の上限はスレッドの CPU 時間で数える）（B-1265）。
- Wasm のゲストを「長く走らせる」試験は、走る量を回数で決めない（インタープリタ〈OpenBSD・NetBSD など〉と遅い VM では、実時間の
  上限の約 1 秒に先に当たり、筋書きから外れる）。止めたい所まで走らせるなら、試験が印を立てるまで回す（shared data）。回数で
  決めるなら、上限の 1/10 より十分に小さくする。確かめは、試験の設定の `interpreter` を `true` にし、
  `[profile.dev.package.pulley-interpreter]` の `opt-level` を 1（約 3 倍遅い）と 0（約 130 倍遅い）に下げた probe で、Linux の
  CI でできる（F-425）。
- 時計の上限の試験で、ゲストを「始めてから N 秒」で終わらせない。`clock` の譲りは、ゲストの最初の命令より前（前の要求の削除・
  context の作成・段の入口）にも来るので、止めた時間がゲストの時計に入らない事がある。ゲストは shared data の印で終わらせ
  （`busy_until_marked`）、止める前に「回り始めた」、終わらせる前に「止まった後の検査を越えて譲った」を、試験の側で確かめる（B-1170）。
- 「切られる」事の試験は、切られなければ終わらないゲストで書く。終わる時刻のあるゲストは、エポックのスレッドが遅れると、切られずに
  終わる（B-1170）。
- shared data の印で試験と話すゲストは、読んだときの CAS で書く。`proxy_get_shared_data` は値を取ってからゲストのアロケータを呼ぶので、その入口で譲ることがあり、CAS なしの書きは、その間に試験が置いた値を消す（B-1170）。
- コールバックが切られたことは、応答が返るまでの poll の回数で見ない。503 の前にログの段が走り、使い回さないモジュールでは新しいインスタンスの起動でも譲る。失敗の記録（`LAST_TRAP`）で見る（B-1170）。
- 譲る位置に依る不具合を CI で探すときは、始める位置をエポックの刻みの中でずらす。続けて回すだけでは、始まりがエポックに揃い、同じ位置でしか譲らない（B-1170）。
- リロードの試験は、リロードの前にそのワーカーへ要求を 1 つ通す（ルートの表が空のワーカーは、古い表を手放す道を通らない。B-1179）。
- `metering = "fuel"` は、ホスト関数の中の時間を数えない（呼び出し 1 回 = 燃料 1）。ホスト関数ばかり呼ぶゲストで「途中で譲る」
  試験を書くなら、`yield_interval_us` を小さくする（F-425）。
- 「遅いと落ちる」向きの試験（実時間の短い上限・短い `sleep` での順序付け・2 秒以下の待ち）を足さない。待ちは届くのを待つ
  だけなら長くする（失敗のときに遅いだけ）。「期限を待たずに抜けた」は、長い期限を渡して「期限より前に戻った」を見る
  （B-808）。
- 単体の試験でソケットを同時に多く開く（目安 50 個より多い）時は、`src/wasm/resident_tests/sets/root.rs` の `many_sockets()` の形にする:
  `crate::system::raise_nofile_limit()` で fd の soft の上限を上げ、static の mutex で直列にする。OpenBSD の既定は soft 128・hard 1024、macOS は soft 256 で、
  Linux の CI では出ない。EMFILE は、並んで走るほかの試験（ランタイムの初期化・一時ファイル）も落とす（F-425）。
- ゲストの 1 回のコールバックで、大きいデータを何百回もホストへ写す試験は書かない。`fuel` の方式でも、実時間の締切（約 1 秒）は燃料と別に効き、試験の
  `max_execution_time_ms` を上げても延びない。何回かの tick に分ける（F-425）。
- 並びや枠の試験は、実時間の眠りで「並んだはず」とせず、数えを見て待つ。あきらめる時刻は値で見る。BSD のゲストでは 2 秒の止まりが普通に起きる（B-1067）。
- 譲りや順番の決まりを変えた時は、「譲る事」を前提にした試験が、変異でまだ赤になるかを確かめ直す（前提が消えると、試験は緑のまま何も見分けなくなる。
  B-1293 の後の B-1067 の E2E）。
- 同じバイナリどうしでも ±15% 揺れる計測の行（TLS の L4・HTTP/2 など）は、7 巡のスループットの符号で退行と決めない。20 巡以上に増やすか、同じスループットの
  巡の要求あたりの命令数で比べる。
- 再試行を足した試験は、変異で「どの回も失敗する」事を確かめる（断言を逆にした枝を繰り返しで回す）。
- 試験の、数の閾値の断言（比・バイト数・ミリ秒の上限）は、測って決めた OS（Linux）だけに置く。ほかの OS では「止まらない・正しい
  バイト」だけを断言する（macOS の kqueue の平文の HTTP/2 で、同じ試験の比が 4〜9 倍になった。B-914・B-927）。
- どうしても実時間の余裕が要る単体は `crate::test_timing::retry_on_stall(閾値, 本体)` で包む。閾値は余裕の半分が目安。
  本体はソケット・実行器・エンジンを毎回作り直す。期限を延ばして遅い試験にしない（B-808）。
- 静的配信で「監視しないルートは古い中身のまま」を断言する E2E は、ファイルを作ってから 2 秒（`RECENT_SECS`）+ 余裕が過ぎてから
  最初の要求を送る。変わったばかりの版の本体は 2 秒で確かめ直し、待たないと、期限切れの後にどの道が先に聞くかで結果が変わる
  （B-1220・B-1247）。
- 生の TLS のクライアントは、握手を長い期限で先に終えてから、短い読みの期限にする。短い期限のまま最初の書き込みに握手を進め
  させると、サーバの返事が遅いだけで `WouldBlock` で落ちる（B-1248）。
- ログの `<試験名>: timing-sensitive test retried after a stall of N ms` は、機械の止まりで失敗してやり直した跡。
  `failed without a stall (widest gap N ms, …)` は止まりで説明できない失敗（本物の退行として調べる）。ゲストの試験の
  後は `grep 'timing-sensitive test'` で拾う。この行は標準エラーへ直接書くので、成功した実行のログにも出る。
- 別スレッドの列の様子を試すときは、そのスレッドを仕事の中の門（チャネルの `recv`）で止め、溜めてから開ける（`cache::disk` の試験の
  `hold`）。溜まる様子が決まった順になり、時間の長さに頼らない（F-355）。
- **Linux の既定ビルドは `src/runtime/reactor/` を 1 行もコンパイルしない。** reactor に触れたら epoll の E2E を必ず回す（F-145）。
- **メッシュの feature（`mesh`・`mesh-istio`・`mesh-linkerd`）は `full` に入っていない。** `src/mesh/` は本体の型（HTTP/2 の
  `H2Service`・`H2StreamPlan`、Proxy-Wasm のエンジンの入口など）を使うので、それらを変えたら
  `cargo clippy --all-targets --features full,mesh-istio,mesh-linkerd -- -D warnings` も回す（F-350）。
- **メッシュの TLS・SDS の変更は、制御プレーンが実際に送る秘密の形でハンドシェイクする試験を通す。** istiod のフィクスチャの
  変換（`tests/mesh_istio_fixtures.rs`）は xDS だけを通し、SDS の秘密を通さない。同じファイルの `agent_secrets`
  （istio-agent の形の `default`・`ROOTCA`〈ConfigMap と同じ形の空の `ca-crl.pem`〉を当て、変換した受け口・クラスタで mTLS の
  ハンドシェイクをする）を回し、秘密の形を変えたらそこに足す。単体とフィクスチャが緑のまま、Istio の既定の構成でサイドカーの
  mTLS が全部失敗していたのは、クラスタで動かすまで見つからなかった（B-704）。
- **Windows / macOS / BSD は Linux のテストを全て通過する不具合を持ち得る。** クロスビルド
  （`packaging/scripts/build-cross.sh --target windows|macos`）に加え、可能なら実機・VM で `cargo test` と E2E を回す
  （BSD・Linux aarch64 は `tools/qemu/`。B-69/B-73/B-81/B-88）。
- **試験のコードの OS で分けた型・項目は、ほかの OS の clippy（`-D warnings`）で落ちる。** Windows の clippy（`full-windows`、
  `--all-targets`）は nightly でしか回らない。`#[cfg(unix)]` でだけ `Drop` を持つ型を明示の `drop(..)` に渡さない（Windows では
  `drop_non_drop`。スコープの終わりまで持つ。B-626 の見直し 3 の `RefusingPort`）。`#[cfg(unix)]` の試験からだけ呼ぶ補助
  （関数・定数・型・`impl`）とその `use` は、同じ `#[cfg(unix)]` を付ける（付けないと Windows で `dead_code`・`unused_imports`）。
- 自己完結型 E2E を `#[cfg(target_os = "linux")]` にするのは、Linux にしか無いものに依る試験だけ（inotify の監視の
  動き・`openat2`・`O_PATH`・seccomp・Landlock）。封じ込め（要求はルートのハンドルの下だけを開く）・リロード・1 つのファイルの
  ルートの試験は、1 段ずつ開く OS（BSD・macOS）でこそ成り立たないといけないので、どの unix でも回す。試験の中の一部の確かめ
  だけが Linux に依るなら、試験ごとではなくその確かめだけを `cfg` で分ける（B-621 の 2 回目: ほぼ全部が Linux だけで、BSD では
  単体の試験しか回っていなかった）。
- 静的配信のルートの中を指す絶対リンクを作る試験は、一時ディレクトリの実体のパス（`tempdir().path().canonicalize()`、
  シェルなら `pwd -P`）で先を書く。macOS の一時ディレクトリは `/var/...` で実体は `/private/var/...` なので、別名のパスで書いた
  リンクは仕様どおり断られる（B-621 の 4 回目: macOS の nightly で単体の試験が落ちた）。
- 単体試験の中で `fork` して `exec` しない子（seccomp・capsicum の試験）は、多スレッドのプロセスの写しで、写るのは fork
  したスレッドだけ。ほかの試験のスレッドがその瞬間に持っていた錠は、子では持ち主のいないまま閉じている。子では libc を
  直に呼ぶ（`prctl`・`mmap`・生の syscall・`_exit`）だけにする。veil の関数を呼ぶなら、その中で取る錠（`Mutex`・ロガー・
  `eprintln!`/`println!` の標準出力の錠）を全部数え、fork の間は親の試験のスレッドがそれを持ち、fork の直後に親と子の
  それぞれが自分の写しを手放す（または試験のバイナリを `--exact <試験名>` で `exec` し直す）。子では panic・`unwrap`・
  ログ・`eprintln!` をせず、結果は `_exit` の終了コードで返す。割り当てに頼るなら、アロケータが fork の前後で自分の錠を
  取り直すこと（FreeBSD の libc の malloc・veil-alloc はそうする）を確かめる。親は `security::wait_forked_child` で上限を
  つけて待つ（期限を過ぎたら子を SIGKILL して失敗にする。上限の無い `waitpid` は `cargo test --lib` 全体を止める。
  B-681: FreeBSD の単体試験の子が `LOG_FILE_DIRS` の錠で止まり、1 時間止まった）。
- 単体試験はプロセスに 1 つのキャッシュ（静的配信の本体キャッシュ `cache::content_cache`・圧縮結果・事前圧縮の表など）を
  共有する。ハンドルごとにキーが分かれても、全体を空にする試験（`clear()`）は並列に走るほかの試験のエントリも消す。試験は
  プロセスのキャッシュでは自分のキーだけを触り、`clear()` は試験の中で作った自分の写し（`ContentCache::new()` など）で
  確かめる。プロセスのキャッシュを空にするしかない試験と、入れたエントリが残っていることに頼る試験（2 回目が当たる・
  `is_cached` が真）は `#[serial_test::serial]`（引数なしの既定グループ）にし、全体の件数（`len() == 0`）でなく自分のキーで
  確かめる。Linux の静的配信はキャッシュに無くてもワーカーの上で開いて読む（F-304）ので、offload の回数だけでは当たったことを
  確かめられない（1 回目の後にディスクの中身を書き換え、キャッシュの中身が返ることで確かめる。B-621 の 6 回目: NetBSD の
  `cargo test --lib` で `both_cache_hit_calls_offload_zero_times` が 1 度落ちた）。
- 大きさ・件数の数を持つキャッシュの `clear()` は、除いた分だけ数を引く（空にした後に 0 を書かない）。`DashMap` はシャードを
  1 つずつ空にするので、空にした後のシャードへ並行して入ったエントリの分まで 0 になり、後でそのエントリを除く `invalidate`・
  掃除が引いて u64 の上限近くへ回り、プロセスの全部の挿入を断る。数の増減は、地図を変えるのと同じシャードの錠の中で行う
  （B-621 の 7 回目。並行して入れながら `clear()` を回し、数が残ったエントリの和に等しいことを確かめる試験がある）。
- **接続のタスクの panic は、次の接続に答えるかだけを見る試験では見えない。** `CatchUnwindFuture` が捕まえて「Task panicked
  during poll」を記録し、ワーカーは次の接続に答え続ける（B-626 の見直し 4: close_notify の後に rustls へ受信を渡すと debug ビルドで
  `debug_assert!` が panic したが、ワーカーは落ちなかった）。panic し得る経路を突く自己完結型 E2E は、veil のログに `panicked` が
  無いことも見る。
- **速さの前提を置いた試験は、読み取りの経路を変えると修正が正しくても落ちる。** B-601 の試験は「veil は送り手より遅く読む」
  （復号する読み捨て）を前提に始めを見ていて、読み捨てが生のソケットを読むようにした（B-626 の見直し 4）ら毎回落ちた。始めの
  合図は、どちらの速さでも成り立つもの（待たされた書き込みが続いた・ソケットの buffer を超える量を書けた）を並べて見る。
- **相手が閉じたことを読み書きの失敗で見る試験は、期限切れ（`WouldBlock`・`TimedOut`）を閉じたと数えない。** 書き込みは
  EPIPE・ECONNRESET・ECONNABORTED、読み取りは EOF（と RST）だけを閉じたと見る。B-601 の試験の送り手は書き込みの失敗なら何でも
  「veil が閉じた」と数え、ソケットの書き込みの期限（10 秒）があるので、veil が読まなくなったまま閉じなくても通っていた（B-626 の
  見直し 5）。外す確認は「閉じない」木（読み捨ての後も接続を持つ）で落ちることまで見る。
- **bind だけして listen しないソケットへの接続が拒まれるかは OS で違う。** Linux・FreeBSD は RST を返して拒むが、OpenBSD は
  CLOSED の状態のソケット宛ての segment を黙って捨てる（接続の期限まで待つ。veil は 502 でなく 504 を返す。NetBSD も同じ）。ソケットの
  無い番号はどの OS も拒む。拒まれる番号を作る補助は、OS を決めてかからずにその場でつないで確かめる（`RefusingPort::reserve`。
  B-626 の見直し 5）。
- **「先に送ったものを相手が処理した」を待つ長さで作らない。** HTTP/2 の本文を HEADERS の後から送る補助は 50ms 待つだけで、
  混んだ機械では veil が HEADERS と本文を 1 回で読んで溜める経路で起動し、ストリーミングを見る試験が落ちた（B-626 の見直し 5 の
  6）。本文を 2 つに分けて送る補助も同じで、2 つを 1 回で読むと記録する本文の大きさが変わった（同じく 7）。相手が順に処理する
  応答を待つ（HTTP/2 は PING の往復。h2 のクライアントは PING をストリームのフレームより先に書くので 2 回待つ。
  `h2_processed_so_far`）か、上流が見出しを受けたことを待つ。確かめで決まらない値は、取り得る値の組で確かめ、その理由を
  試験に書く。
- **相手に何かを読ませる試験は、それが相手に届いたことも見る。** 壊れたバイトを送って読み捨てが落ちないことを見る試験は、
  書くのが遅れて veil が閉じた後に届くと、何も読まれずに通る。閉じずに待った後に RST が届いていない（`take_error()` が
  `Ok(None)`）ことを見る（読み捨てが読み切って閉じれば RST は届かない。B-626 の見直し 5）。
- `docker/Dockerfile.*` の cacher 段と builder 段は同じ `--profile dist` でビルドする（ずらすと依存を 2 回ビルドする。F-184）。
- コンテナイメージのビルド（`docker/Dockerfile.*`）は中で `cargo test --lib` を走らせる。単体テストは
  `tests/` 配下のフィクスチャを読まない（ビルドコンテキストに無い。証明書は `rcgen` で生成）、
  io_uring を必須にしない（ビルドのサンドボックスは io_uring を拒否する。可用性を見てスキップ）。
  dev-check・ci の実行機では io_uring が使えるので、守りの無い試験は nightly のイメージのビルドで初めて落ちる（B-1097）。
- 足した単体試験は、絞った filter のほかに、lib の全部を 1 回流す（ほかの試験との干渉は、絞ると見えない。F-425）。
- 自己完結型 E2E の起動の待ちは、ポートが開いたら終わる待ちにして期限を長めに取る（Proxy-Wasm のモジュールを読む構成は
  `WASM_STARTUP`。NetBSD・OpenBSD は常に Pulley で読み込みが遅い。B-637）。起動のログの行はポートが開いた後にロガーのスレッドが
  書くので、ログの行を確かめるときは `wait_until` で待つ（ポートが開いた直後に 1 度だけ読まない。B-638・B-1168）。
- E2E の生のクライアントは `standalone::connect(port)`（期限を指定するなら `connect_local`）を使う。期限なしのブロッキングの
  `TcpStream::connect` を足さない。起動・停止の待ちと、拒まれる・つながらないことを確かめる所は `connect_once`（やり直さない）。
- 試験のポートは、その OS のエフェメラルの範囲の外に取る。範囲は実行時に読む（FreeBSD の既定は 10000-65535、OpenBSD は 1024-49151 で、
  「20000 台なら下」は成り立たない。`tests/standalone/mod.rs` の `free_port`。B-1105）。
- クライアントが閉じた HTTP/3 接続の後始末（アクセスログの行・メトリクス）を待つ試験は、veil が接続を片付ける時刻で上限を決める。
  CONNECTION_CLOSE を受けたら draining（3×PTO。混んだ機械では RTT の標本で数秒）の後、取りこぼしたらアイドルの期限（既定 30 秒）の
  後なので、その試験だけ `[http3] max_idle_timeout` を短くして待ちをそれより長く取り、要求の間はクライアントの PING で保つ（B-678）。
- クラスタの E2E（`tools/k8s/`）で釣り合わせの状態（failure accrual・外れ値の除外・重み）を確かめるときは、決まった回数の慣らしや
  `sleep` で足りると決めず、観測できる条件（失敗を見た後に続けて成功する、など）を期限つきで待ってから測る。条件に一度も
  達しなければ、確かめていないので落とす。宛先の制御プレーンの最初の更新・ポリシーの購読は、Pod の準備（`rollout status`）より
  遅れ得る。不合格の行には、後から原因を分ける材料（Pod の再起動の数・EndpointSlice・プロキシのログ）を出す（B-710）。
  「届いた」の数えは、その相手だけが返す応答（試験の失敗する方の 500）で数え、接続の失敗・プロキシの 502/503 は別に数えて行に
  出す（届いた証にならない。B-710 の見直し）。
- クラスタの E2E で `rollout restart` の後に Pod を判定する（注入・証明書の期限など）ときは、終わりかけの古い Pod
  （`deletionTimestamp` のあるもの）を除き、残る全部の Pod が条件を満たすまで期限つきで待つ（`{.items[*]…}` を `grep` するだけ
  だと、古い Pod が満たして通る）。`deploy/<名前>` で指す読み取り（`kubectl exec`・`linkerd diagnostics proxy-metrics`）は古い
  Pod を選び得るので、比べる 2 つの値は名前で決めた同じ Pod から読む（B-712）。
- 静的配信のキャッシュの単体試験は、ワーカーを自前の `cache::local::Local`（`Local::new()` と `make_worker(種)`）と自前の
  共有の表で模し、`*_in` の関数に渡す（スレッドローカルの索引は同じスレッドの前の試験のものが残る。複数のワーカーは複数の
  `Local` で模せる）。上限の試験は、複数のスレッドを `Barrier` で揃えて上限のちょうどで入れ、数 = 表の中身の和 = 上限を見る（F-361・B-690）。
- 単体は、プロセスに 1 つの状態（static・`OnceLock`・アトミックの旗）を書き換えない。要る時は、試験のビルドだけスレッドごとにする。
  製品のコードが「一度失敗したら以後は使わない」と覚える旗（`runtime::io` の `RWF_NOWAIT` など）も同じ。プロセスに 1 つだと、
  失敗する側を使う試験（`/proc` を読む）の後の試験が、すべて別の経路を通る（B-960）。
- 確保の数えの断言（`alloc-stats`）は、名前で絞った実行だけで緑にしない。lib の全部を 1 スレッドで回す job（nightly の
  `unit (alloc-stats)`）で見る（B-960: 別の単体が立てたプロセスに 1 つの旗で、絞った実行では出ない 20 回の差が出た）。
- 新しく足した単体は、Linux 以外（macOS・Windows）でも回してから報告する。Linux のワーカーの上の道だけを見て期待を書くと、
  offload の道だけを通る OS で赤になる（B-960 の 2 巡目: 長さ 0 のファイルの単体が Windows・macOS で赤）。
- 鍵の比べ（ハッシュの衝突）の試験は、試験だけの写しでなく実際に引く関数を通す（`At::with_hash` で 2 つの鍵を索引の同じ位置に
  置く）。比べを消した変異体で落ちることを確かめる（F-361 の見直し 7）。死んだ数（`DEATHS`）はプロセスに 1 つで並行する試験も
  動かすので、試験はスレッドごとの数（`local::deaths_noted_here()`）の差を見る。ワーカーの `Local` を作らずに `ThisThread` を
  使う試験（兄弟の probe が `ThisThread` の open_file_cache を引く経路など）は、新しいスレッドで `enter_worker()` してから回す
  （試験のスレッドのスレッドローカルを汚さない）。
- 単体試験は、開いたファイル記述子の上限（`RLIMIT_NOFILE` のソフトの値）が OpenBSD の既定の **128** より大きいことを前提に
  しない。1 つの試験が同時に開いたままにする fd は **64 件まで**にする（同じ試験のバイナリの試験は並行して 1 つの上限を分け合う。
  単体試験のバイナリは、自己完結型 E2E の入口〈B-359〉と違って上限を引き上げない）。大きな件数が要る確かめ（索引の上限・見回りの
  予算など）は、fd を持たない中身（本体・圧縮結果のエントリ、試験用の `Held`）で書き、fd を持つ経路の配線は少ない件数で確かめる
  （F-361 の `a_lowered_bound_*`。600 件の open_file_cache を開いたままにした試験が OpenBSD の仮想機械で EMFILE になった）。
- inode の番号の使い回しを再現する試験は、消す前に open_file_cache のエントリを外して fd を閉じる（開いている間は番号が空かない）。
  使い回すかはファイルシステムによる（tmpfs・btrfs は使い回さない）ので、確かめられなかったときは出力に印を出し、緑だけで確かめた
  ことにしない（`B-624: not exercised` が無いことを見る。B-624）。
- 競合を直した試験は、競合を実際に起こせた回数を数え、0 回なら失敗にする。`openat2` の `..` の競合は、`..` を多く通る長いリンクと、
  別のディレクトリの rename を往復するスレッドで確実に起こせる（B-753）。
- E2E は直接 `cargo test` せず `tests/e2e_setup.sh` を使う。残存プロセスは `pkill -x veil` で止める（`-f` は自シェルを巻き込む）。
- 詳細は [docs/guide/testing.md](../guide/testing.md)・[tests/README.md](../../tests/README.md)。
- 文書とメッセージの検査（CI の `messages` のジョブ。cargo は要らない）: `python3 tools/lint/check-messages.py`・
  `python3 tools/lint/check-user-docs.py`・`python3 tools/lint/check-agents-md.py`（`AGENTS.md` の憲章が変わっていないこと・
  `## ディレクトリ構成` の中身・`AGENTS.md` と `docs/dev/` の相対リンク）。
- 上限を「一瞬も超えない」ことの試験は、見張りのスレッドが数を読み続けるだけでは足りない（先に読んで確かめ、足してから
  戻す形の窓は数 ns で、見張りは見つけられずに通った。F-355 の変異）。予約の関数だけを複数のスレッドで回し続け、各スレッドが
  自分の予約の直後に数を見る試験を別に置く（断られるだけの大きさと、2 つは入らない大きさの両方）。
- 上流が応答の後にすぐ閉じる試験は、上流が PING の返事を待ってから閉じる（veil が全部のフレームを処理したことが決まる。
  待つ長さに頼らない）。試験のクライアントの h2 クレートは、小さな DATA フレームを溜めると `too_many_data_frames` で接続を切る
  ので、1 フレームを 1000 バイト程度にする（B-771）。
- 待たされる書き込みの経路の試験は、止められる入出力で 1 回目の poll を必ず待たせる。本物のソケットでは、協調の予算切れ
  （reactor で約 1/16）のときしか待たないので、退行が繰り返しでしか見えない（B-856）。
- 表（`HashMap`）の走査の順で通る枝が変わる試験は、走査の順を読んで相手を選び、通る枝を固定する（B-856）。
- 閉じた相手への書き込みの失敗を許す試験は、`BrokenPipe`・`ConnectionReset` に加えて `NotConnected` も許す（macOS は `ENOTCONN` を
  返すことがある。B-856）。
- 票が試験を足すときは、枝の確かめに Windows の単体のビルド（`dev-check.yml` の `os=windows command=test-lib`）を入れる。unix
  だけの補助関数を呼ぶ試験は、Linux・macOS では通り、Windows でコンパイルが落ちる（B-901）。
- 試験の偽の上流を「未読を残して close すれば RST が出る」に頼らせない。Linux・macOS は RST を出すが、FreeBSD は FIN を出す。
  RST が要る試験は `SO_LINGER` を 0 にして閉じる（B-851・B-911）。
- 試験のクライアントのソケットの設定は、接続の直後に行う。サーバが先に閉じ得る試験で、書いた後に設定すると、BSD では溜まった
  エラーが設定の呼び出しから返る（B-935）。
- プロセスで共有の物（offload のプール）を塞ぐ試験は、自分用の物を作って塞ぐ（`offload::own_pools`。`OffloadStall` は済み）。
  別のスレッドの完了を待つ輪は `yield_now` だけで回らず、眠るか通知を待つ（並んだ試験の数だけ CPU を使い切り、待っている相手と
  取り合う。B-949。NetBSD のゲストでは、回り続けるスレッドが在る間、`Condvar::notify_all` で起こされて同じ `Mutex` を取り合うスレッドが
  18 秒進まなかった）。
- 静的配信の offload の回数を縛る試験は、Linux ではワーカーの上で開ける長さ（1024 バイト）を超える名前で開く（いつも offload を通り、回数が
  カーネルのキャッシュの具合で変わらない）。確保の回数は、`alloc-stats` のビルドの `alloc_stats::allocs_here`（スレッドごと。試験だけ）で、
  同じスレッドの 2 回目の要求を数える（B-948）。
- 静的配信の単体は、Linux のワーカーの上で開いて読む道と、offload の道の両方で成り立つ断言にする。Linux 以外（macOS・Windows・BSD）は
  offload の道だけを通るので、Linux の CI が緑でも赤になる。offload の道だけに在る枝は、`open_and_read` を直接呼ぶ単体で、Linux の CI でも
  通す（B-948 の 3 巡目: 表の知識で決めた丸ごと読みを、開く前の版の同一性で決めていた）。
- 時間を測る E2E は、期限と送る間隔・止める長さの間に余裕を取り（間隔は期限の 1/5 以下が目安）、クライアントの側の遅れを試験が自分で
  測って、遅れて判定できない回だけやり直す（回数に上限。上限に達したら測った値を付けて失敗）。重い VM のゲストやランナーでは、
  試験のクライアントが 1 秒を超えて走れないことがある（B-972）。
- Go のフィルタの E2E（`tests/standalone/b975_go_sdk_tests.rs`）は、`CI` が在る時は `GOTOOLCHAIN` で Go の版を固定して試験の中で組む。
  無い時は手元の `go` だけを使い（`GOTOOLCHAIN=local`）、組めなければ理由を出して飛ばす。版を上げる時は定数 `GO` を直す（B-975）。
- GitHub の API の回数（1 時間 5,000 回）は、全部の担当と親で共有の資源。実行の確かめは `gh run list` の 1 回で全部を、150 秒以上あけて
  行う。`gh run watch` と、実行ごとの `gh run view` の輪を使わない（2026-12-24 に使い切った）。`gh api rate_limit` の値でなく、応答の
  見出しを信じる。
- 鎖の台本の「終わりの印」は、段の台本が作る印と別の名前にする（段の印は 1 回目の終わりにできる）。
- ファイルシステムや環境に依る断言（`RWF_NOWAIT` が使えるか・確保の回数）を足した枝は、統合の前に nightly も回す（イメージのビルドは
  overlayfs の上で lib の試験を回す）。
- 統合の材料の「基点」は、その枝が積まれた元の枝の先頭を明示する（main との merge-base ではない。まだ main に無い枝の上に積んだレーンは、
  基点を取り違えると、既に入った変更と衝突する）。
- 試験の台（黙る上流など）に付ける時間の期限は、試験の意味に要る物だけにする（スレッドを残さないための期限を短くしない。B-1007）。
- Rust の stable が上がると、clippy の新しい lint で、全部の枝が同時に赤になる（1.101.0 の `unnecessary_box_pin`。B-1040）。lint の直しは
  1 つの単位で先に main の候補へ入れ、古い基点の枝の手直しは、dev-check の `toolchain` に前の版を指定して回す。
- 試験の台の側が、測っている最中の資源（本文の受信端など）を手放すと、製品は正しくクレジットを返すので、数が時々ずれる（B-1038）。
  測り終えた合図まで持つ。繰り返し（×20）は、io_uring と epoll の両方で回す（片方でだけ出る）。
- 経過時間を測る行を、1 スレッドのクライアントで並べる試験では、ほかの行の準備（大きい本文の組み立て）の時間が経過に入る（B-1042）。
  上限は、気づかない時の値（期限・諦めの時間）と見分けられる範囲で決め、きわどい上限にしない。
- E2E の台の上流は、届いた分だけ解き進める（読むたびに最初から解き直すと、費用が本文の長さの 2 乗になり、遅い OS のゲストで、製品でなく
  台が期限を超える。B-1104）。
- 自己完結型 E2E の偽の上流の受け付けは、`tests/standalone/mod.rs` の `incoming_until_test_end`（tokio の上流は
  `tokio_incoming_until_test_end`）を使う。期限なしのブロッキングの `accept` の輪を書かない（OpenBSD で、接続が列に在るのに
  起こされない事が在る。B-1167）。自分で終わらない
  受け付けは、試験の後も口（と tokio のランタイム）が試験のプロセスに残り、全部を回すと記述子の上限（OpenBSD は 1024）に
  当たる（B-1144）。
- Wasm のゲストが「走っている間にほかの要求が読まれる」ことを前提にする E2E は、譲る回数を 1,024 より十分に多くする
  （`yield_interval_us` を小さくし、`fuel` の計り方では燃料を使う輪を入れる。io_uring の実行器は 1,024 回の poll ごとにしか
  I/O を取り込まない。B-1144）。
- 試験が期限で落ちた時は、製品を疑う前に、台の側の費用（上流・クライアントの読み書きの形）を測る。

## 計測の原則（交互 A/B）

手順と最新の結果は [docs/perf/README.md](../perf/README.md)・[tools/perf/README.md](../../tools/perf/README.md) にある。

- 計測は、流した組の全部の場合を表で読む。見たい場合（大きいファイル）だけを読むと、同じ組の別の場合（100 KiB）の退行を読み落とす
  （F-408 の第 1 段の −23% を、統合の後の計測まで見逃した。B-932）。
- 命令数/要求が同じでも、処理量と CPU/要求が動く退行が在る（列の並び直しでキャッシュから落ちる形。B-937）。命令数の判定だけで「退行なし」と
  しない。処理量・CPU/要求・サイクルを同じ表で読む。
- 遠隔の計測の機械へ標準入力で送る台本は login シェルでない。ビルドをする台本は先頭で PATH を通す。
- 性能改善は**交互 A/B** で確認する（時間をまたいだ比較は無意味）。両バックエンド・複数サイズ（3B と 54KB）で測る。
- 比較対象と**同じ条件**で測る（nginx 側にも `open_file_cache`、kTLS は両方オフ等）。キャッシュの有効化条件を満たす構成で測る。
- 蓄積するコストは定常状態で測る（`READ_TIMEOUT` を超える持続負荷の後）。allocs/req の削減とスループット改善は別の主張。
- ベースラインは `git worktree` で対象コミットを取り出してビルドする（`docker build` は作業ツリーをコピーする）。
- errors 列が跳ねている行はスループットより先に見る（0 rps は「測れていない」可能性）。
- HTTP/3 で 1 接続が止まって負荷ツールが指定の秒数を越えた回（h2load の `errored` が `-m` の倍数）は、比べる前に外し、外した回数を
  側ごとに書く（`proxy_ab.py` は 1.5 倍を越えた回・エラーのある回に `stretched` を付けて `--summary` で外し、外した回数を `cut b/n` に出す。
  外した回の出力は `<out>.raw/` に残る。B-677。止まる原因は再現できていない。B-609）。
- 命令の内訳は、試験の中でトラップフラグを立てて 1 命令ずつ数えると、perf の無いランナーでも関数ごとに出せる
  （`probe/b1153-trace-*` の `probe_trace.rs`。`memcpy` の分は CPU で変わる。B-1153）。
- 速さの判定はサイクルと rps で行う。命令数は下がっても速くなるとは限らない（F-297）。フューチャの大きさを出す一時的なパッチを入れた
  ビルドは計測に使わない（要求ごとに +3,900 サイクルになった）。
- ビルドごとのコードの配置だけで JSON の行が 15% 動く（命令数は同じでフロントエンドの停止・分岐予測ミスが増える）。小さな変更の効果は、
  環境変数で切り替えられる一時的なビルドを 1 つ作り、同じバイナリの中で比べる（`api_ab.py --base-env`。B-339）。
- 同じバイナリの A/A の広がりが判定したい差より大きい機械（共有の計測機は 10〜20% 動く）では、rps と CPU 時間でなく
  ユーザー空間の要求あたりの命令数（`proxy_ab.py` の `insn_per_req`。1% ほどに収まる）で比べる。システムコールの費用は含まないので
  `sys_us_per_req` で別に見る（F-357）。
- 要求の経路のシステムコールを足す・減らす変更は、`insn_per_req`（ユーザー空間だけ）では見えないので、要求あたりのシステム
  コールの表（キャッシュに当たる・ワーカーの上で開く・offload で開くの各経路、変更の前と後）をコードを読んで作り、チケットに
  載せる（B-621 の 2 回目: `fcntl` が 1 回増えたのを命令数の表は示さなかった。計測で数える列は F-362）。
- 命令数/要求はユーザー空間の分だけで、システムコールの数や種類が変わる退行は見えない。`proxy_ab.py` の `syscr`・`syscw`・`vcsw` の列も
  並べて読む（F-413）。`syscr`・`syscw` は `recv`・`send`・io_uring の操作を数えない（F-414）。
- release（`[profile.release]` は cargo 既定の `codegen-units = 16`・thin-local LTO）では、変えていない関数の命令数が要求あたり
  数十〜数百命令動く。コード生成単位の効果で、変えていない関数の間でインライン化が入れ替わる（B-562 の第 2 段の callgrind:
  ランタイムのタイマーの `Sleep::poll` −257 と `TimerState::register` +178 等、HPACK の `StaticTable::find_exact` −622 と `name_range`
  +343・`encode` +192、HTTP/1.1 の接続のループは release で +88・dist で +5）。要求あたり数十命令の差の採否は `--profile dist`
  （fat LTO・`codegen-units = 1`）のビルドで判定し、release の値も並べて書く。dist でも次は動く:
  - 同じバイナリを 2 回 callgrind に掛けた A/A（dist は同じソースをビルドし直しても同じバイナリになる）で、合計は HTTP/1.1 で
    1〜75、HTTP/2 で 35〜50 命令、関数ではランタイムのタイマー・実行器・HPACK の符号化（±20〜30）。HTTP/3 は送信の束ね方で合計が
    数千命令、`process_h3_events` も ±35 動くので、関数ごとに A/A と並べ、合計では判定しない。
  - インライン化される小さな関数を変えると、それを取り込む関数のレジスタの割り当てが変わる（`IpStr::as_str` の範囲の検査を
    外すと HTTP/3 の `process_h3_events` でメモリの読みが要求あたり 39 増えた）。
  - 呼び出しの連なりの上の関数のスタックの枠の大きさが変わると、下の関数がスタックの配列に掛ける `memset`・`memcpy` の宛先の
    整列が変わり、同じ大きさでも命令数が動く（HTTP/1.1 の 512 バイトの `memset` で +7。`serve_cleartext` の枠が変わった）。
  dist のビルドを callgrind で関数ごとに見るときは記号を残す（`--config 'profile.dist.strip=false'`。記号の除去はコード生成を
  変えない）。
- ループバックではサーバの `send(2)` が相手の受信と起床の費用を払う。負荷ツールが回り続ける（`epoll_wait(0)`）とこの費用が消えて
  サーバのシステム時間が半分になるので、固定レートは次の予定まで眠り、全接続を順に使う（`tools/perf/veil-load`。F-295）。
- 要求あたりの命令数（`insn_per_req`）も計測機の状態で動く。同じ計測の中で、同じバイナリの epoll の `h1_proxy` が、計測機が混んで
  rps が落ちた周は 3B で 0.5〜0.6%（150k→59k）・54KB で 1.1〜1.7%（100k→40k）多く、計測をまたぐと同じバイナリの中央値が 0.9% 動いた
  （理由は確かめていない）。別々の計測の値を比べない。同じ計測の中でも、`--out` の TSV で各周の base と new の rps を見て、rps が
  揃った周の組の比でも確かめる。
- 比べる 2 つのバイナリは土台を揃える（変更だけが違う組にする）。B-602 の見直しで報告された 4 つの修正の「epoll で 1%」は、報告に
  使ったバイナリの組（62d02764 → a5ec8fde）では本当にあった（1 要求ずつ流しても +1.04%）が、その差の大半は土台（62d02764 は後で
  取り下げた静的配信の修正を含む）から来ていた。49f2eb99 を土台にすると、同じ 4 つの修正は要求あたり約 +39 命令（epoll の
  `h1_proxy_3b`。B-602）。
- 計測の道具の暖機は、要求の数で終える（途中の要求を捨てて終わる形〈時間で打ち切る負荷〉は、去ったクライアントの扱いが違う 2 つの版で、
  測る窓の頭の状態〈上流の接続のプール〉を変える。B-925）。
- 要求あたり数十命令の差は、リリース（`[profile.release]`。codegen-units は cargo 既定）ではコードの分け方・レジスタの割り当てで
  動き得る。B-602 では、測る経路を変えていない 2 つの木（違いは閉じる経路だけ）の、修正の前との差がリリースで 20〜30 動いた
  （epoll の `h1_proxy_3b` +42 → +20、io_uring +18 → -1）が、`--profile dist`（fat LTO・codegen-units 1）では 0〜9 だった
  （+27 → +26、+24 → +22）。数十命令の差は dist のバイナリで判断し（dist の A/A も取る。シンボルは
  `CARGO_PROFILE_DIST_STRIP=none` で残す）、リリースの数を横に並べて報告する。
- 静的配信のキャッシュの経路は `proxy_ab.py --compressed --precompressed`（圧縮結果のキャッシュ・事前圧縮の兄弟の表に当たる
  `*_zfile_54k`・`*_pcfile_54k`。負荷のツールが gzip を受け付ける）と `_file_` の行で測る。ワーカーの索引の費用（1 ワーカーと N
  ワーカーの差）は `alloc-stats` のビルドの `veil_alloc_live_bytes` で、全部のワーカーが全部のファイルを引いた後に見る
  （`[performance] concentrate_connections = false`。集めると一部のワーカーしか引かない。F-361）。
- 命令数のカウンタ（perf_event）を veil のスレッドに付けた計測は、タイミングで出る不具合を隠すことがある。rps・CPU・時間切れの向きが
  カウンタの有無で食い違ったら、カウンタ無しを正とする。中継の経路（`_proxy_`・`l4`）を変える時は、最初に 1 回、カウンタ無しでも回す
  （B-774: 前の半二重の L4 の TLS 終端の中継は、カウンタ無しだと 54 KiB の応答で接続が止まり、rps が約 17% 低かった。カウンタ付きでは
  古い側が約 19% 速くなり、直した側が CPU +2.4% の「退行」に見えた。10 回とも同じ向きだったので、回数を増やしても気づけない）。
- A/B の集計（`proxy_ab.py --summary`）は、誤り・時間切れの在る回と延びた回を中央値から除外する。除外された回の数（`cut b/n`）が片側に
  偏っていたら、表を読む前に、その回の中身（`--excluded-only`。時間切れ・誤り・延び）を見る（計測ホストの時計の飛びによる延びは両側に同じ
  割合で出る。片側だけの時間切れは、止まる不具合の印であり得る）。
- veil を包みの台本から起動した回・`/proc` を定期に読んだ回の値を、標準の道具の値と並べて比べない（カウンタが veil に付かなくなり、
  条件が変わる）。比べるのは、同じ条件の中の前後だけ。
- 計測ホストの 1 つの clone を複数の台本で共有する時は、`git checkout` とビルドとバイナリの写しを同じロックの中で行い、ビルドの後に
  `HEAD` が狙いのコミットであることを確かめてから写す。ロックの外で checkout してからロックを待つ形は、待つ間に別の台本の checkout が
  入り、別のコミットを黙ってビルドする。道具（`tools/perf`）だけを使う台本は、`git archive` で道具を写して使う。
- 遠隔のシェルへ 1 行で渡す `A && B && C &` は、AND の列ごと背景になり、その標準入力は `/dev/null` になる（先頭の `cat > file` が 0 バイトを
  書く）。ファイルを置く呼び出しと、起動する呼び出しを分ける。
- 標準の場合（GET・100 KB の POST）は協調の予算（B-816）を使い切らない。予算・実行器・TLS の読みの輪を変えた時は、大きい上りの
  場合でも測る（F-405。それまでは道具の写しの `POST_BODY` を書き換えて測る）。
- A/B の計測は、両側で「動いている接続の数」が同じことを確かめてから、p99・サイクル・処理量を読む。片側が接続を止めていると、
  その側は順番待ちが短く見える（`proxy_ab.py` の `littles` の列の印と `--active`。B-891）。
- wrk の timeout の数は、終わった要求の遅延から数える。止まったきりの接続は、エラーにも timeout にも出ない（B-891）。
- `[profile.release]` は cargo 既定のまま。配布は `[profile.dist]`（fat LTO）。`panic = "abort"` は禁止（F-147）。
- 計測で、1 行だけが増えて見えた時は、その行の A/A の揺れを見て、同じ組を測り直してから退行と決める（上流が TLS の HTTP/3 の小さい応答の
  行は、命令数が回ごとに ±6% 揺れる）。
