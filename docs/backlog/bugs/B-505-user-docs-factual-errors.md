# B-505: 利用者向けの文書の事実の誤り・リンク切れ・古い記述・食い違い（v0.12.0 の前の見直し）

**状態: 完了（2026-11-29、feat/v0120-docs-cleanup。2026-11-27 起票。親は [F-339](../features/F-339-v0120-user-docs-review.md)。表の `tls.md:352` の「要確認」の行は [B-508](B-508-landlock-cert-dir-note-unverified.md) へ分けた。レビューで見つけた「降格の後に bind する」は [B-507](B-507-privileged-port-bind-after-privilege-drop.md)）**

## 出典

- 外部の指摘（`docs/artifacts/v0120-docs/input/checklist-1-facts.md` の D-01〜D-15、`checklist-2-cleanup.md` の C-17）を
  main（a8d0cccc）と突き合わせ、正しかった分。直した後の文は、指摘の案ではなく今の実装で確かめ直したものを書く
  （指摘の案のうち誤っていたものは「当てないもの」に書いた）。
- 突き合わせの途中で見つけた分（指摘に無い）。リンクの検査の出力は `docs/artifacts/v0120-docs/verify/linkcheck-before.txt`、
  検証の記録は `docs/artifacts/v0120-docs/`。

文の削り方（[F-340](../features/F-340-user-docs-remove-tickets-history-internals.md)）や構成（[F-341](../features/F-341-user-docs-structure.md)）の
方針に関わらず直す。F-340・F-341 より先に、小さなコミットで直す。英日の両方を同じコミットで直す。

## 事象と直し方

### 1. 目次（D-01・D-02）

| 箇所 | 事象 | 直し方 |
|---|---|---|
| `README.md:166-186`、`docs/readme/README.ja.md:167-187` | `## Documentation` の表が 21 本。索引（`docs/guide/README.md`・`ja/README.md`）の 28 本から container・library-kit・library-production・kubernetes・mesh・migration-nginx・migration-envoy が欠ける | 索引と同じ順で 7 行を足す |
| 同じ表 | ラベルが索引とずれる: running（`Running, validation, reload & shutdown` ↔ 索引 `Install, configuration file, validation, reload & shutdown`）、observability（Grafana のダッシュボードが無い）、VDS の行にスキーマ（`vds-schema.json`）のリンクが無い。日本語版も同じ | 索引と同じラベルにする。README.ja.md からのスキーマのリンクは `../guide/vds-schema.json`（`ja/` の下には無い） |

F-341 で索引を目的別に組み直すときは、README の表も同じ形にする（それまでは 28 本の写しで揃える）。

### 2. リンク切れ・無いファイルへの参照

| 箇所 | 事象 | 直し方 |
|---|---|---|
| `docs/guide/performance.md:401-414`、`docs/guide/ja/testing.md:55-67`（D-03・D-04） | `docs/perf/results_raw.tsv` は無い（`docs/perf/` は README と用途別の TSV 15 本と `platform_verification.md`）。「Latest results / 最新結果」が 2026-07-16 の v0.5.0 の値のまま | 数を消し、`docs/perf/README.md` を指す 1 文にする（数は書き写さない）。ローカルの計測の出力が `tools/perf/results/results_raw.tsv` であることは残す。`ja/performance.md` と英語の `testing.md` には該当なし（英日で段落の置き場所が逆。F-341 で揃える） |
| `docs/guide/mesh.md:188`、`docs/guide/ja/mesh.md:177` | `../perf/README.md#service-mesh` の節が無い（メッシュの表は `docs/perf/README.md` を最新の結果だけに書き直したときに消えた） | 「完全な表は docs/perf」の文を消す（ガイドの表は残す） |
| `docs/guide/ja/migration-envoy.md:302` | `vds.md#resource-types` は英語の見出しのアンカー | `vds.md#リソースの種類` |
| `docs/guide/ja/migration-nginx.md:93` | `routing.md#h2c-http2-over-cleartext-proxy` は英語の見出しのアンカー | `routing.md#h2c-http2-over-cleartext-プロキシ` |
| `docs/guide/testing.md:20`、`docs/guide/ja/testing.md:20` | `src/runtime/executor.rs` は無い（`src/runtime/uring/executor.rs`） | パスを直す |

`docs/artifacts/`（git の管理外）・`docs/backlog/` を指す記述は F-340 で消す（`platforms.md:32,39,58-60,100`・`security.md:453-468`・`library.md:1440,1462`〈日 `:1359,1379`〉、日本語版も）。`library.md:823,1421` は試験・計測の台本が結果を書く先の説明なので、「台本が手元に書く（git の管理外）」と書き換えて残す。

### 3. 古い記述（削除した依存・既定値・版）

| ID | 箇所 | 事象 | 直し方 |
|---|---|---|---|
| D-06 | `tls.md:118`、`ja/tls.md:118` | 「monoio (io_uring) との完全な非同期統合」（monoio は依存に無い） | 「Linux（既定の io_uring と `--features epoll` の両方）と FreeBSD で動く」（`veil_ktls` は `ktls` の feature かつ Linux または FreeBSD。`build.rs:318-319`） |
| D-07 | `security.md:231`、`ja/security.md:222` | seccomp の表の io_uring の行の用途が「monoio runtime」 | 「io_uring のランタイム（Linux の既定。`--features epoll` のビルドでは epoll の syscall に替わる）」 |
| D-07 | `security.md:446`、`ja/security.md:437`、同じ節の `security.md:426-427,431`・`ja/security.md:417-418,422` | パニックの保護は「`monoio::spawn` のタスクだけ」。表と実装の箇条は「各接続のタスクを包む」「影響を受けた接続だけが終わる」と、全部の接続が守られるように書く | 「TCP の接続ごとのタスク（HTTP/1.1・HTTP/2 の接続、L4 のセッション、メッシュの接続）を守る（API のハンドラ〈`src/api/dispatch.rs:128`〉と offload のジョブは別に捕まえる）。HTTP/3 のワーカー、HTTP/2 のストリームのタスク（2 回目からの poll）、上流の HTTP/2 の多重化のアクター（`src/http2/upstream_mux.rs:235`）などの素のタスクのパニックは、accept のループ・ランタイムの初期化と同じくワーカーを止める」（`spawn_*with_panic_catch` を使うのは `src/listener_workers.rs:397`・`src/l4/`・`src/mesh/`・`src/server.rs:289` だけ。HTTP/2 のストリームは `src/proxy/h2.rs:638-643` の `spawn_inline_with`、HTTP/3 は `block_on` の中）。素の `runtime::spawn` は捕まえないので「`runtime::spawn` のタスク」とは書かない。表と箇条も同じ範囲に揃える |
| D-08 | `references.md:9`、`ja/references.md:9` | Core Libraries の先頭が monoio | 行を消す（非同期ランタイムは veil 自身の実装。外部のリンクにしない） |
| （見つけた分） | `references.md:31-32`、`ja/references.md:31-32` | ctrlc を「Graceful Shutdown のシグナル処理」、signal-hook を「SIGHUP の処理」と書く | ctrlc は Windows の Ctrl-C・Ctrl-Break 用（`Cargo.toml:803-806`）、signal-hook は unix の SIGINT・SIGTERM・SIGHUP 用 |
| D-09 | `examples/config.toml:250`、`contrib/config/config.toml:114` | 「tokio のチャネルは monoio ランタイムと互換性がありません」 | 行を消す（指摘の案「独自ランタイムと互換性が無い」は根拠が無い。`tokio::sync` は実行器に依存しない）。前後の ftlog の説明の整理は F-340 |
| D-10 | `library-production.md:120-121`、`ja/library-production.md:118` | Swagger UI は「ブラウザで unpkg.com からスクリプトを読む」 | 既定（`openapi_docs_ui = "embedded"`）は同梱のファイルを配り外へ通信しない。`"cdn"` は `openapi_docs_cdn_url`（既定は jsDelivr の `swagger-ui-dist@5.34.0`）から読む。`openapi-ui-embedded` の無いビルドは既定が `"cdn"`（`src/api/swagger_ui.rs:25,44-60`、`library.md:249-250` と同じ説明）。前後の「公開 API では OpenAPI を切る」助言は残す |
| D-11 | `configuration.md:147`、`ja/configuration.md:143` | `server_header_value` の既定が「プロトコルごとに `veil/http1.1` 等」 | `# Default: "veil" (the same value on HTTP/1.1, HTTP/2 and HTTP/3)`（`configuration.md:578` と同じ文） |
| D-12 | `contrib/config/config.toml:92-96` | 同上 | `examples/config.toml:171-174` と同じ文（contrib の設定を残すかは F-341 で決める。消すなら直さない） |
| D-13 | `third_party/wasmtime/README.veil.md:170` | 手順の例が `version = "40.0.0"` | 版を書かない（「今の版」）。今の版は 36.0.21（`third_party/wasmtime/Cargo.toml:22-23`）で、指摘の 36.0.20 ではない |
| （見つけた分） | 同 `:113`・`:50`・`:122-123`・`:137`・`:165`・`:169`・`:46`・`:141`・`:143`・`:164`・`:171`・`:176` | crates.io の wasmtime を「36.0.18」、パッケージ名を `veil-wasmtime`（今は `veil-proxy-wasmtime`）と書く。差分を「2 点だけ」と書くが、`:142-143` は `rustfmt.toml` を「差分 3 点目」と呼び、`:176` は `stack_switching/stack/unix.rs` を「### 3.」と書く（番号が二重）。`:79`「これ以外のファイルは一切変更していない」・`:154`「`src/` 以下は 1 行も変更していない」も `:176` と食い違う | 版は書かず「同じ版」、名前は `veil-proxy-wasmtime`。差分は `Cargo.toml`・`build.rs`・`rustfmt.toml`・`stack_switching/stack/unix.rs` の 4 つと `[[test]]` の後始末で、番号を 1 本に振り直し（`:176` の節を `:70` の節の後へ）、`:79`・`:154` もこれに合わせる。`:6-35` の日付付きの版上げの記録は残す |
| D-14 | `testing.md:13-17,37,151,165,175,208-214,220-232`、`ja/testing.md:13-17,35,158,172,182,215-221,227-239` | テストの数が 3 系統（1044/55+/565、883、469/12/23〈日は 24〉）でずれ、ツリーに `benches/wasm.rs` が無い。冒頭の表の 1044・565 も古い（grep の概数で E2E は 587、単体は 1,500 を超える） | 数をすべて消す（表は種類と回し方だけにする。数えるなら `cargo test … -- --list`）。`:151,165,175` の見出し「Unit Tests (469 tests)」等は数を外すと `:50,63,70` と同じ見出しになり、アンカーが `-1` 付きになる（今は指すリンクが無い）ので、重ならない名前（例: 「Unit test coverage」）にする。`benches/wasm.rs` を足す。ツリーの `main.rs  # 103 unit tests` は誤り（`src/main.rs` に試験は無い）なので消す。`Dockerfile.musl` は `cargo test --lib --features "${CARGO_FEATURES}"`（既定 full、失敗したら直列で 1 回やり直す） |
| （見つけた分） | `testing.md:54-60`、`ja/testing.md:77-83` | 単体テストの例が `cargo test --features full --bin veil`（単体テストはライブラリにあり、0 件しか走らない） | `cargo test --lib --features full`（モジュールを絞る例も `--lib`） |
| D-15 | `platforms.md:27-34`、`ja/platforms.md:27-37` | 「`bsd-vm.sh` は FreeBSD/OpenBSD の 4 通り」「NetBSD は `bsd-vm.sh`/`build-bsd.sh` に未組み込み（F-140 の残り）」「この開発環境には NetBSD の C クロスコンパイラが無い」 | 6 通り（FreeBSD・OpenBSD・NetBSD × x86_64・aarch64）。NetBSD も VM の中のネイティブビルドが公式の経路（`bsd-vm.sh:110-111,144,190-191,325-328`、`build-bsd.sh`、`dist.yml:377`）。チケットと開発環境の文は消す。NetBSD の Wasm に `paxctl +m` が要ることは残す |
| （見つけた分） | `platforms.md:16`、`ja/platforms.md:16` | `veil-wasmtime` に改名と書く（今は `veil-proxy-wasmtime`） | F-340 で表のセルを縮めるときに vendoring の名前ごと消す。残すなら名前を直す |
| （見つけた分） | `building.md:9-20,44-50,98-100`、`ja/building.md` の同じ箇所 | 依存の表が cmake を「`http3` のときだけ」、nasm を「常に要る」と書き、`:18-20` の手順は `apt-get install -y cmake nasm`。`:48` のコメントは「既定のビルドは cmake・nasm が要らない」で、続く `:49-50` のコンテナの例は cmake を入れない（`:44-45` は入れる）。`:100` は「`http3` の無い既定のビルドは cmake が要らない」。libclang と C・C++ のコンパイラが無い | cmake は常に要る。nasm が要るのは Windows x86_64 向けのビルドだけ（aws-lc-sys 0.45 の `builder/cmake_builder.rs:685-700`）。libclang も常に要る（aws-lc-sys の `bindgen`〈`Cargo.toml:985`〉と boring-sys がどちらも bindgen を使う。`library.md:107` は「C のコンパイラ・CMake・libclang」と正しく書く）。Linux は aws-lc-sys の libssl（`Cargo.toml:985` の `features = ["ssl", …]` は optional でない。aws-lc-sys 0.45 の cc のビルダーは libssl を作れず CMake に落ちる）、他の OS は `boring`（`:758,997,1008`、optional でない）が CMake で BoringSSL を作る。指摘の C-04 の案も同じ誤りを書いている。Linux 以外は boring-sys が BoringSSL（C++）を作るので C++ のコンパイラも要る（`boring-sys` 4.22.0 の `build/main.rs:215-235,655`）。Debian・Ubuntu の例は `build-essential cmake libclang-dev` にし、cmake を入れないコンテナの例（`:49-50`）は消すか cmake を入れる。書くなら、Windows aarch64（MSVC）は clang-cl も要り、nasm は `AWS_LC_SYS_PREBUILT_NASM=1` で要らなくできる（同 `cmake_builder.rs:685-708`）。`Cargo.lock` の aws-lc-sys は 0.45.0（Gemini の ans-02 の「0.46.0」は誤り） |
| （見つけた分） | `building.md:112`、`ja/building.md:112` | `full-freebsd` の説明が `build-cross.sh --target freebsd` を挙げる（その経路は消した。`build-cross.sh` は案内を出して止まる） | 消す。FreeBSD は VM の中のネイティブビルドだけ（`platforms.md:35-44`） |
| （見つけた分） | `building.md:111`、`ja/building.md:111` | `full` の中身の列挙に `opentelemetry`・`admin`・`access-log`・`l4-proxy`・`vds`・`acme`・`jwt` が無い | `Cargo.toml:426-439` の通りに並べる（`bump-version.sh` の対象ではないので手で揃える） |
| （見つけた分） | `admin-api.md:16`、`ja/admin-api.md:16` | `/__admin/stats` を「uptime とサーキットブレーカーの状態」（日本語版は「uptime 等」）。返すのは `{"uptime_secs":N}` だけ（`src/proxy/h1.rs:1547-1548`、`src/proxy/mod.rs:210-214`） | 返すものの通りに書く |
| （見つけた分。nit） | `library.md:858`、`ja/library.md:813` | `src/graphql.rs` を「約 100 行」（実際は 161 行） | 行数を書かない |
| （見つけた分） | `migration-nginx.md:80,458`、`ja/migration-nginx.md:79,456` | nginx の `open_file_cache` の対応を `[open_file_cache]` と書く。その節は無く、最上位の知らない節は黙って無視される（`Config` に `deny_unknown_fields` は無い） | `[performance] open_file_cache_*`（全体）と `[route.open_file_cache]`（ルートごと。`src/config/mod.rs:508`）。`[static_file_cache]` と両方が要ることは残す |
| （見つけた分） | `migration-nginx.md:59`、`ja/migration-nginx.md:58` | `ssl_ciphers` を「≈ 固定の安全な組（rustls）」 | `[tls] cipher_suites`（`tls.md` の暗号スイートの節へのリンク） |
| （見つけた分） | `tls.md:27-44,68-69,110,114`、`ja/tls.md:27-44,69,110,114`（TLS ライブラリと kTLS の節の全体） | 「rustls（既定。kTLS を使わないとき）」と「rustls + kTLS（`--features ktls`）」を別のビルドのように書き、ビルドの例・有効にする手順（「2. Build with ktls feature」）・見出し「With ktls feature enabled (`--features ktls`)」が `--features ktls` のビルドを前提にする | `ktls` は既定のビルドに入る（外れるのは `--no-default-features` だけ）。使うかは `ktls_enabled` で決める（下の 4 の kTLS の行と同じ回に直す） |
| （見つけた分） | `running.md:367,377`、`ja/running.md:357,367` | capability mode に入れない構成（起動時の fail-closed の条件と、リロードを拒む箇条）に、h2c・HTTP のリダイレクトのリスナー（英）、平文のリスナー（`listen_cleartext`。英日）を挙げる | 入れないのは `[[l4]]` と HTTP/3 だけで、平文のリスナーは妨げにならない（`src/config/loaded.rs:1409-1424` の `CapModeFacts` は `has_l4`・`http3` だけ。リロードの判定 `:1499-1521` も同じ関数）。英日とも「`[[l4]]`・HTTP/3」にし、h2c・リダイレクト・平文のリスナーを消す（日本語版に合わせない） |
| （見つけた分） | `examples/config.toml:1655-1660` | Pulley の注記が `veil-wasmtime` と書き、「false を指定すると起動時に警告ログが出る」と 3 つの OS に書く（警告を出すのは OpenBSD・NetBSD だけ。`src/wasm/types.rs:323-336`） | 名前は消すか `veil-proxy-wasmtime`。警告は「OpenBSD・NetBSD で `[wasm] enabled = true` のとき、`interpreter = true` を書かない限り（既定の false を含む）出る。FreeBSD aarch64 は出ない」と書く（警告の検査は `[wasm] enabled` のときだけ。`src/config/validate.rs:486-488`。contrib の `:1071` も、残すなら同じ） |
| （見つけた分） | `examples/config.toml:1520-1552` | GSO・GRO の説明と `# gso_gro_enabled = false` が、コメントの `# [http3.compression]`（`:1507`）の後ろ（`[admin]` の前）にある。表の見出しとキーの両方のコメントを外すと `gso_gro_enabled` が `[http3.compression]` に入り、黙って無視される（`[http3]` のキー。`src/config/mod.rs:1145`。`CompressionConfig` に `deny_unknown_fields` は無い）。「デフォルト: true」の直後の例も `false`（他のキーは既定値を例に書く） | ブロックを `# [http3.compression]` より前（`[http3]` のキーの並び）へ移し、例を `true` にするか「切るとき」と書き添える（Gemini の ans-02） |
| （見つけた分） | `examples/config.toml:362` | 「詳細は docs/perf/README.md の『FreeBSD の kTLS は大きな応答で不利』節」と書くが、その節は無い（文の中の表記なのでリンクの検査では見えない） | 消す（結論〈ハードウェアのオフロードが無い FreeBSD では `ktls_enabled = false`〉は残す。測った数と環境は F-340 で消す） |
| （見つけた分。Gemini の ans-03） | `examples/config.toml:1971-2014` | HTTPS の上流の例で、`# [upstreams."https-pool"]`（`:1971`）の途中に `#   [upstreams."https-pool".health_check]`（`:1979`）があり、その後ろに上流そのもののキー（`# tls_insecure`〈`:1992`〉・`# tls_client_cert`・`# tls_client_key`・`# tls_ca`・`# expected_san`〈`:2002-2005`〉・`# http2`〈`:2014`〉）が置かれている。コメントを外すと全部が `health_check` の表に入り、黙って無視される（`HealthCheckConfig` に `deny_unknown_fields` は無い。`src/config/mod.rs:368-370`）。上流の mTLS・信頼の起点・SAN の検証が効かないまま動く | `health_check` のブロック（`:1979-1988`）を上流のキーの後ろ（`:2014` の後）へ移す |
| （見つけた分。Gemini の ans-03） | `examples/config.toml:1721-1745` | `# [[wasm.modules]]` の例で、別の書き方として示す `# # [wasm.modules.configuration]`（`:1729-1732`）の後ろに、モジュールそのもののキー（`# instance_reuse`〈`:1738`〉・`# # failure_policy`・`# # data_files`〈`:1741,1745`〉）がある。表の書き方を選んでコメントを外すと、これらはプラグインへ渡す設定（`PluginConfiguration::Table`。`src/wasm_plugin_config.rs:28-33`）に入り、veil の設定としては効かない | `# # [wasm.modules.configuration]` の例を `:1745` の後ろ（`[wasm.modules.capabilities]` の前）へ移す |

### 4. 文書の間の食い違い（C-17 と、見つけた分）

| 箇所 | 事象 | 正しい仕様（根拠） | 直し方 |
|---|---|---|---|
| `routing.md:761`、`ja/routing.md:749`、`contrib/config/config.toml:463`（残すなら） | `seccomp_mode = "strict"` を「違反で SIGKILL」 | プロセス全体を `SIGSYS` で終える（`SECCOMP_RET_KILL_PROCESS`、`src/security.rs:1145-1151`、`security.md:52-55`。4.14 より前のカーネルは違反したスレッドだけを終える） | `SIGSYS` にする（節を security.md へ移すのは F-341） |
| `security.md:31-36`、`ja/security.md:31-36`、`routing.md:778`、`ja/routing.md:766` | Landlock の ABI の表が v4 = 「ioctl の権限」（security.md）。routing.md の v4 =「ネットワークの制限（FS は変わらない）」は、veil がネットワークを制限すると読める | v4（6.7+）でカーネルが TCP の bind・connect の規則を足すが、veil は使わない（`handled_access_net: 0`、`src/security.rs:1569-1572`）。FS の権利は v3 と同じ。v5（6.10+）が `IOCTL_DEV`（`src/security.rs:1505-1561`） | 両方の表を「v4: カーネルが TCP の bind・connect の規則を足す（veil は使わない）。FS の権利は v3 と同じ」「v5: `IOCTL_DEV`」にする |
| `features.md:26`、`ja/features.md:26` | WebSocket に「(Fixed/Adaptive polling modes)」 | `websocket_poll_*` は読み飛ばされる（`routing.md:669`、`protocols.md:330`）。HTTP/2・HTTP/3 の拡張 CONNECT は既定で無効（`src/config/mod.rs:920,1383`） | 消す。拡張 CONNECT を書くなら、`[http2]`・`[http3]` に `enable_connect_protocol = true` が要ることを添える |
| `routing.md:857-860`、`ja/routing.md:844-847` | ルートの設定の表に `websocket_poll_*` が既定値付きの有効なキーとして載る | 同上。ただし `websocket_poll_mode` の不正な値は今も設定のエラーになる（`src/config/net_policy.rs:300-322`） | 行を消す（`routing.md:669` の「受け付けて無視する」の 1 行は残し、不正な値はエラーになることを足す） |
| `wasm.md:33-34,281`、`ja/wasm.md:33-34,268` | `interpreter` は「OpenBSD では常に true」 | OpenBSD・NetBSD（全アーキ）と FreeBSD aarch64 で、値に関わらず Pulley を使う（`src/wasm/registry.rs:60-65`、`build.rs:343-360`、`wasm.md:16`） | 3 つを書く。「forced to true」は値を書き換えるように読めるので「値に関わらず Pulley で動く」と書く |
| `tls.md:120-122`・`:107-110`、`ja/tls.md` の同じ節 | 「既定のビルド（rustls）は kTLS 非対応、`--features ktls` でビルド」 | `ktls` は既定の feature（`Cargo.toml:186`）。有効にするのは `[tls] ktls_enabled = true`（既定 `false`） | 既定のビルドに入っており、設定で有効にすると書く。確かめ方: `git grep -e '--features ktls' -- docs/guide` が計測の手順の外で 0 件 |
| `examples/config.toml:353`、`configuration.md:253`、`ja/configuration.md:247`、`contrib/config/config.toml:210`（残すなら） | `ktls_enabled` のコメントが「feature flag 必須 / requires feature flag」 | 同上（既定のビルドに入っている） | 「既定のビルドに入っている。`ktls_enabled = true` で有効にする」にする |
| `tls.md:48-53`、`ja/tls.md` の同じ節 | kTLS を Linux だけの機能として書く | FreeBSD にもある（`build.rs:318`、`platforms.md:14`） | FreeBSD も書く（FreeBSD の注意は `platforms.md` へのリンク）。`modprobe tls` 等の手順（`:65,95,107-109`）は Linux の手順だと書く |
| `performance.md:433-439`、`ja/performance.md:380-387` | kTLS の比較を「1. `cargo build --release`（kTLS 無し）/ 2. `--features ktls`」で行う | 同じビルドで `ktls_enabled` を切り替える | 手順を直す |
| `security.md:246-301`、`ja/security.md:245-292`（見つけた分） | 手動インストールが設定を `/var/etc/veil/config.toml`（0.8.x の場所。`running.md:99`）に置き、`contrib/config/config.toml` をコピーする。systemd の例は `User=veil`・`ReadOnlyPaths=/var/etc/veil` | 今の unit（`contrib/systemd/veil.service:19,32-36,44-46`）は `-c` を付けずに `/etc/veil/config.toml` を読み、root で起動して特権を落とす | `/etc/veil` にし、例の unit を `contrib/systemd/veil.service` に合わせる（コピーする設定は F-341 の決定に従う）。その unit は root で起動して `User=` を書かないので、設定に `[security] drop_privileges_user = "veil"`・`drop_privileges_group = "veil"` を書くことを残す事実として書く（書かないと root のまま動く。パッケージの設定は `packaging/defaults/security/linux-package.toml:1-25` で降格・seccomp・Landlock を入れている。`running.md:166-182` の最小の設定には `[security]` が無い）。コピーする設定は、F-341 の 7 の推奨では `render-defaults.sh linux-package <dir>` で作る deb・rpm と同じ設定 |
| `packaging/README.md:696`（見つけた分） | `contrib/config/config.toml` を「パッケージ用デフォルト設定」と書く | パッケージが入れるのは `packaging/defaults/` から作った設定（`packaging/scripts/build.sh:318`、`render-defaults.sh`） | `packaging/defaults/` を正本と書き、contrib の設定はサンプル（F-341 で消すなら行ごと消す） |
| `ja/configuration.md:31-32`（見つけた分） | 既定値の表に `[logging] app_file_path`・`error_file_path` の 2 行が無い | 英語版 `configuration.md:32-33` にある | 日本語版に足す |
| `wasm.md:273-286`、`ja/wasm.md:260-273`（見つけた分） | 「`[wasm.defaults]` の設定」の表に `[wasm]` のキー 5 つ（`interpreter`・`metering`・`grpc_connect_timeout_ms`・`http_call_max_timeout_ms`・`shared_data_max_keys`）が混ざる。表の通りに `[wasm.defaults]` へ書くと黙って無視される | `WasmDefaults` のキーは `max_execution_time_ms`・`yield_interval_us`・`pooling`・`failure_policy` だけで、`deny_unknown_fields` も無い（`src/wasm/types.rs:10-53,101-123`）。設定例（`wasm.md:28-38`）と `examples/config.toml` は `[wasm]` に置いている | 表を `[wasm]` と `[wasm.defaults]` の 2 つに分ける。見出し「Default Settings」は `[wasm.defaults]` の側に残す（`docs/releases/v0.10.0.md:250`・`v0.10.1.md:117` が `failure_policy` の説明として `#default-settings` を指す） |
| `wasm.md:16`、`ja/wasm.md:16`（見つけた分） | 「`interpreter = false` を明示すると起動時に警告」 | OpenBSD・NetBSD では、`[wasm] enabled = true` のとき `interpreter = true` を書かない限り（既定の false を含む）警告する。FreeBSD aarch64 は警告しない（`src/wasm/types.rs:323-336`、`src/config/validate.rs:486-488`） | 条件をこの通りに書く（`examples/config.toml:1655-1660` の行と同じ回に直す） |
| `wasm.md:12`、`ja/wasm.md:12`（見つけた分） | 読まない旧名のキャッシュを `<module>.wasm.cwasm` だけ書く | v0.11.0 は Pulley のとき `<module>.wasm.pulley.cwasm` も作っていた（`git show v0.11.0:src/wasm/registry.rs` の `:280`）。どちらも読まず消さない（`src/wasm/registry.rs:341-350,448-470`） | 旧名を 2 つとも書く（Pulley を使う OpenBSD・NetBSD・FreeBSD aarch64 の利用者の手元に残る） |
| `features.md:13`、`ja/features.md:13`（見つけた分） | HTTP/3 に「0-RTT connection establishment」 | 0-RTT のデータは受けるが、h3 の層はハンドシェイクの完了の後に作るので、要求はクライアントの Finished を確かめてから処理する（`src/http3_server/mod.rs:1422-1430`、`protocols.md:167`、`security.md:406-413`）。外部の指摘の C-02 の案「0-RTT handshake support」も同じ誤り | 消すか、この通りに書く |
| `performance.md:110,116`、`ja/performance.md:108,114`、`configuration.md:200`、`ja/configuration.md:194`、`examples/config.toml:472`、`contrib/config/config.toml:278`（残すなら）（見つけた分） | SO_REUSEPORT のカーネルの既定の振り分けを「3 タプル（プロトコル + 送信元 IP + 送信元ポート）」 | 送信元・宛先のアドレスとポートの 4 タプルのハッシュ。同じ節の注記（英 `:121`・日 `:119`）も 4 タプルと書く | 4 タプルに直す。確かめ方: `git grep -n -i -E '3元タプル\|3-tuple' -- docs/guide examples` が 0 件 |
| `performance.md:106-140`、`ja/performance.md` の同じ節（見つけた分） | CBPF の節に、接続の集約（`concentrate_connections`、既定 true。`src/config/mod.rs:1786-1789`）が有効な間は集約の CBPF が `reuseport_balancing` を置き換えることが無い（`:184` の集約の節にだけある） | HTTP の TCP リスナーだけが集約の対象（`src/listener_workers.rs:265-271`）。`[[l4]]` の TCP リスナーは `concentrate_connections` に関わらず `reuseport_balancing` の CBPF を付ける（`src/l4/server.rs:201-206`、`src/server.rs:845-856`）。集約のプログラムを付けられないとき（seccomp のプロファイル等）は警告して `reuseport_balancing` のままになる（`src/active_workers.rs:859-867`） | 1 文足す: 「HTTP の TCP リスナーでは、接続の集約（既定 true）が有効な間は集約のプログラムが `reuseport_balancing` に代わる。`reuseport_balancing` が効くのは、`concentrate_connections = false` のとき・`[[l4]]` のリスナー・集約のプログラムを付けられなかったとき」 |
| `performance.md:149,184`、`ja/performance.md:147,176`、`configuration.md:39`、`ja/configuration.md:38`、`examples/config.toml:477,482`（見つけた分） | 集約の対象を「Linux の TCP リスナー」と書き、対象外に UDS と HTTP/3 だけを挙げる | `[[l4]]` の TCP リスナーも対象外（上の行） | 対象を「HTTP の TCP リスナー（Linux）」にし、対象外に `[[l4]]` を足す |
| `tls.md:327`、`ja/tls.md:316`、`platforms.md:14,89-95`、`ja/platforms.md:14,79-86`（見つけた分） | HTTP/3 の設定をメモリの上で作り直すことを「capsicum の capability mode でもリロードが動く理由」と書く | HTTP/3 があると capability mode に入らない（`src/config/loaded.rs:1416-1424`、`running.md:367`）。capability mode の下の再読み込みは HTTP/1.1・HTTP/2 の dirfd の経路（`src/tls_reload.rs:45,65`） | capability mode の説明は HTTP/1.1・HTTP/2 に限る |
| `tls.md:352`、`ja/tls.md:341`（見つけた分。**要確認**） | 「Landlock を有効にするなら証明書のディレクトリを `landlock_read_paths` に入れる」 | リロードのスレッドは Landlock より前に起動し（`src/entry.rs:511` → `:871`）、Landlock は呼んだスレッドにしか掛からない（`src/security.rs:1706-1709`）ので、要らない見込み | Landlock を有効にし、証明書を `landlock_read_paths` の外に置いて自動リロードが動くかを E2E で確かめてから、注記を消すか直す（`src/entry.rs:481-484` の同じコメントは範囲の外）。E2E は [B-508](B-508-landlock-cert-dir-note-unverified.md) へ分けた |
| `configuration.md:49`、`ja/configuration.md:47`（見つけた分。nit） | `static_file_cache` の対象を「HTTP/2・HTTP/3 と kTLS 無効の HTTP/1.1」 | FreeBSD の平文 HTTP/1.1 は常に `sendfile(2)` で送る（同じ文書の `:305-307`） | `:305-307` と同じ範囲に揃える |
| `observability.md:90-96`、`ja/observability.md:91-93`（見つけた分） | メトリクスの実行時の切り替えを内部の Rust API（`veil::metrics::set_metrics_runtime_enabled`）で示す（日本語版は文だけ） | 利用者が切り替えるのは `[prometheus] enabled` を変えて設定を再読み込みする（SIGHUP。`src/config/loaded.rs:322,1055`、`src/entry.rs:558`） | 英日とも「`[prometheus] enabled` を変えて再読み込みする（無効の間は `/__metrics` が 404 で、記録もしない）」にし、Rust の例を消す |
| `ja/l4-proxy.md`（見つけた分） | gRPC の TCP プロキシ（gRPC のヘルスチェック付き）の例が無い（英語版は `l4-proxy.md:80-98`） | — | 日本語版に足す |
| `ja/load-balancing.md:151,166,181`（見つけた分。nit） | ヘルスチェックの例が `[upstreams."…".health_check]` だけで、親の `[upstreams."…"]`（`algorithm`・`servers`）が無い（英語版は `:151,173,195` にある） | — | 英語版と同じ例にする |
| `ja/features.md:74`、`ja/vds.md:6,36,102,204`、`docs/readme/README.ja.md:26`、`examples/config.toml:2991,3009,3023`（見つけた分） | 中国語の「長輪詢」を使う | 日本語では「ロングポーリング」 | 直す。`ja/vds.md:204` は見出し（`#### 長輪詢・304・ACK・NACK`）なのでアンカーが変わるが、指すリンクは 0 本（F-342 の `--headings` の基準はこの直しの後のコミットにする） |
| `features.md:12,28`、`ja/features.md:12,28`（見つけた分。nit） | H2C Server の項目が 2 回ある | — | F-340 で features を書き直すときに 1 つにする |
| `security.md:56-60`、`ja/security.md:56-61`（見つけた分。nit） | 注記の中身が英日で違う（英は `seccomp-epoll.json` に触れ、日は 404 の説明を足す） | — | F-340 で `openat2` の注記を書き直すときに同じ事実に揃える |
| `ja/migration-nginx.md:60,94,95`（見つけた分。nit） | 英語版（`:61,95,96`）はアンカー付きのリンク、日本語版はファイル名だけ | — | F-340 で見出しを直した後の日本語のアンカーを付ける |
| `tls.md:286`、`ja/tls.md:277`（見つけた分。Gemini の ans-03） | 同じ節の `:258-259`（日 `:251`）は「上流ごとの `tls_client_cert`・`tls_ca`・`expected_san` は `tls_insecure` より優先する」と書き、`:286`（日 `:277`）は「`tls_insecure = true` はすべてに優先する」と書く | 上流ごとの TLS のキーがあれば `TlsProfile::Custom` が `tls_insecure` の設定を上書きする（`src/config/upstream_group.rs:828-831`、`src/config/loaded.rs:624-628`）。`tls_insecure = true` が勝つのは `[tls_client] ca` に対してだけ | `:286` を「`tls_insecure = true` は `[tls_client] ca` より優先する（上流ごとの `tls_client_cert`・`tls_ca`・`expected_san` があれば、上の節のとおりそちらが優先する）」に直す |
| `platforms.md`・`ja/platforms.md`（見つけた分） | 英だけに veil-alloc の 3 か所（`:18,67-74`）と F-136 の箇条書き（`:89`）がある（英 100 行・日 92 行） | — | F-340・F-341 で書き直すときに同じ事実に揃える（アロケータは 1 行とリンク） |

### 5. 開発者向けの文書の古い記述（利用者向けの文書から指されているもの）

| 箇所 | 事象 | 直し方 |
|---|---|---|
| `packaging/README.md:272-273` | vendoring の wasmtime を「crates.io の 36.0.17」「`veil-wasmtime`」と書く | 版は書かず、名前は `veil-proxy-wasmtime` |
| `packaging/README.md:256-265` | NetBSD を「2026-07-29 に setup/provision まで確認済み」と書く（今は 6 通りの VM でビルドと E2E が回り、`dist.yml:377` が NetBSD 10.1 x86_64 をビルドする） | 今の状態を書く |
| `packaging/README.md:382` | `full-freebsd` の入手経路に `build-cross.sh --target freebsd`（消した経路） | `bsd-vm.sh freebsd …` だけにする |
| `packaging/README.md:151,158` | ビルドの依存の表が「`cmake`, `nasm` は `full` フィーチャーのため」、手順が `apt-get install -y cmake nasm` | cmake と libclang は常に要り、nasm は Windows x86_64 向けだけ（上の 3 の `building.md` の行）。`building.md` と同じ事実に揃える |
| `packaging/README.md:507-510` | `AWS_LC_SYS_NO_PREFIX` を「Linux/FreeBSD = `1`」 | FreeBSD は `0`（`.cargo/config.toml:60-61`。`building.md:104` の「FreeBSD → `0`」が正しい。ただし `building.md:104`〈日も〉の「→ `0`」の列挙には NetBSD が無い〈`.cargo/config.toml:77-78` は 0〉。`building.md:103-106` は F-341 の 2 で消すので、残すときだけ NetBSD を足す） |
| `packaging/README.md:445,475`（nit） | 設計を `docs/artifacts/f125_windows_macos_design.md` と書く（git の管理外で、リポジトリに無い） | チケット `docs/backlog/features/F-125-windows-macos.md` を指す |

## 指摘のうち当てないもの（誤り・古い・直す必要が無い）

| 指摘 | 判定 | 理由 |
|---|---|---|
| D-05（compression-cache.md の monoio） | 誤り | 1f8468dd（F-257）で英日とも消えている。案の「ディスクキャッシュ（`runtime::offload`）」を入れると、使われていないディスク層（`disk_path` 等は「まだ効かない」と書いてある）を機能として載せ直すことになる |
| D-13 の版 | 一部誤り | 正しい版は 36.0.21。「現在 36.0.19」とされた `:40` はもう「現在 36.0.21」 |
| D-03 の案の文 | 一部誤り | 「v0.5.0 以降の過去の計測は docs/perf」は誤り（`docs/perf/README.md:5`: 最新の結果だけ、過去は git の履歴）。「nginx との比較（gRPC・WebSocket・L4 を含む）」は誤り（`tools/perf/vs_nginx.py:26-27` が gRPC・WebSocket を除く。L4 の平文は HTTP/1.1 の構成として比べている〈`docs/perf/README.md:70`〉）。「TLS 終端が支配的・平文 L4 は最大 2.2 倍・L7 はノイズ内」は v0.5.0 の結論で、今のデータでは成り立たない |
| D-07 の案の文 | 一部誤り | 「`runtime::spawn` のタスクだけ」は誤り（上の表） |
| D-09 の案の文 | 誤り | 上の表 |
| C-01 の migration-nginx の `proxy_cache` の案 | 古い | 今の文は「メモリだけ（ディスクとルートごとの大きさは未対応）、全クライアントのプロトコルと上流」（`migration-nginx.md:110`、F-257 の後）。案の「HTTP/1.1 のクライアントと `http://` の上流だけ」は誤りになる |
| C-17 の README の `version = "0.11"` | 直す必要が無い | `tools/release/bump-version.sh` の 3b が `package = "veil-proxy…", version = "X.Y"` を追跡下の全 md・toml・rs・html で書き換える |
| 数（C-01 の 444、C-15 の 137・64、C-12 の 1,180/1,166 行、C-14 の 1,618 行） | 古い | 数え直すと 458（`docs/guide/` 58 本）、136・31、1,153/1,132 行、1,560/1,461 行 |

## 範囲の外の気づき（このチケットでは直さない）

コードのコメント・rustdoc（F-339 の範囲の外）にも同じ種類の古い記述がある。利用者には見えない（`src/main.rs` はバイナリで docs.rs に載らない）ので、別のコミットで直す。

- `src/main.rs:3,9,30,73,87`: 削除した ktls2 クレートを使っていると書く。
- `Cargo.toml:596-597`: rustls のプロバイダを「OpenBSD だけ ring」と書く（NetBSD も ring。`src/tls_provider.rs:30-35`）。
- `src/security.rs:46`: `src/runtime/executor.rs` を指す。
- `src/config/compression.rs:603`: seccomp の strict を「SIGKILL」と書く（`SIGSYS`）。
- `tools/qemu/bsd-vm.sh:3,10`: 冒頭の説明が「FreeBSD/OpenBSD の 4 通り」（NetBSD を足して 6 通り）。
- `src/security.rs:793,1413-1417,1463`、`src/wasm/types.rs:28`: 文書と同じ誤り（strict = SIGKILL、ABI の v4 = ioctl、Pulley は OpenBSD だけ）。文書の誤りの出所と思われる。
- `src/config/mod.rs:1782`、`src/config/log_config.rs:36`: カーネルの既定の振り分けを 3 タプルと書く（4 タプル）。
- `src/config/mod.rs:1793`: `cpu_affinity = "cores"` を「0.12 までの既定」と書く（v0.11.0 にはキーが無く、常に固定していた。「0.11 までの動き」）。
- `deploy/kubernetes/base/config.toml:55`: 「長輪詢」（例の設定のコメント。F-339 の決めること 5 で例の設定を範囲に入れるなら、4 の「長輪詢」の行に足す）。
- `contrib/systemd/veil.service`（確かめていない気づき）: `User=` の無い unit の `LogsDirectory=veil`・`CacheDirectory=veil` は、起動のたびに
  ディレクトリの所有者を unit の利用者（root）に揃え直し得る（降格した veil が書けなくなるか、パッケージの `chown` と合うかを実機の systemd で見る）。
  `PrivateTmp=yes` の下の `/var/tmp/veil` は unit だけの場所で、ホストの `/var/tmp/veil` とは別（`:98` のコメントはこの前提を書いていない）。
- 挙動の気づき（文書ではない）: HTTP/3 のイベントループと HTTP/2 のストリームのタスク（2 回目からの poll）はパニックを捕まえないので、そこでのパニックはワーカーを止める（上の D-07）。文書は今の挙動の通りに直す。守る範囲を広げるかは別のチケットで決める。

## 確かめ方

- F-343 の検査（できるまでは `docs/artifacts/v0120-docs/` の試作）で、利用者向けの文書の相対リンクとアンカーの切れが 0。
- `git grep -n -i monoio -- README.md docs/readme docs/guide SECURITY.md examples contrib` が否定の文（「tokio/monoio に依存しない」）だけ。
- `git grep -n -E 'veil/http(1\.1|2|3)|results_raw\.tsv|unpkg\.com|--bin veil' -- docs/guide examples contrib` が、ローカルの出力のパス（`tools/perf/results/results_raw.tsv`）だけ。
- `check-guide-configs.py`（全体の設定の例を持つ文書。Docker が要る）と `cargo test --lib --features full shipped_config_toml_parses_and_validates`
  が通る（`packaging/defaults/` を触ったときだけ `render-defaults.sh --check` も）。英日の両方を直したこと。

## 関連

- 親: [F-339](../features/F-339-v0120-user-docs-review.md)
- 過去の文書の誤りの直し: [B-488](B-488-protocol-docs-stale-claims.md)、[B-297](B-297-zero-copy-compression-docs-mismatch.md)、[B-345](B-345-logging-removed-keys-in-docs.md)
