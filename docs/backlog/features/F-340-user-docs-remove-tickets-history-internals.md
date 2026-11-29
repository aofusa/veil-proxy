# F-340: 利用者向けの文書からチケット番号・経緯・内部実装の記述を除く

**状態: 完了（2026-11-29、feat/v0120-docs-cleanup。2026-11-27 起票。親は [F-339](F-339-v0120-user-docs-review.md)）**

## 背景

- 外部の指摘の C-01〜C-03・C-06〜C-09・C-11・C-15: 機能を足し、不具合を直すたびに、チケット番号・前の版との比較・内部の関数名・
  開発機の事情・計測の経緯が利用者向けの文書にそのまま足されてきた。初めて読む人にも、運用中に調べる人にも要らない。
- 2026-11-27 の main で数えたチケット番号（`(?<![A-Za-z0-9_])[FB]-[0-9]+(?![0-9])`）: `docs/guide/` の 58 本に 458 個
  （多い順に features 38・38、platforms 34・36、library 24・24、performance 18・11、wasm 16・16、tls 14・14、routing 12・13）、
  `SECURITY.md` に 8 個、`examples/config.toml` に 136 個、`contrib/config/config.toml` に 31 個（外部の指摘は 444・137・64 と書いたが、
  数え直した値はこの通り）。ファイルごとの数は `docs/artifacts/v0120-docs/verify/docmetrics.txt`。

## 何を消し、何を残すか

| 区分 | 例 | 扱い |
|---|---|---|
| チケット番号 | `(F-183)`・`(B-76)`・見出しの `（F-219）`・`planned (F-226)` | 消す。まだ無い機能は「まだ無い」とだけ書く（計画の番号を書かない） |
| 前の版との比較・経緯 | `before v0.10.0 …`・`Before F-183 …`・`(the default of earlier versions)`・`v0.7.0 / v0.8.0 の表`・`B-76 より前は壊れていた` | 消す。上げる人に要る注意は、出した版の変更なら `docs/releases/v<版>.md`（v0.9.0 から）か GitHub Releases（v0.8.0 まで）にあることを確かめてから消す（無ければリリースノートに足すのではなく、手引きに 1 文の注意として残す）。**まだ出していない変更**（v0.11.0 の後。`git log v0.11.0..HEAD -S'<文>'` で分かる）の注意は、消す文を [F-339](F-339-v0120-user-docs-review.md) の「v0.12.0 のリリースノートへ渡すもの」へ写してから消す。上げる作業の手順そのもの（`running.md:99` の 0.8.x の設定の置き場所）は残す（ガイドに「上げるとき」の節は無い） |
| 内部の名前 | 関数・型・モジュールの名前（`tls_reload::pem_mtime`・`config::load_backend` 等）、`src/…` のパス | 消すか、利用者の言葉（何が起きるか・どの設定か）に書き換える |
| 開発機・計測の事情 | 開発機のカーネルの版、`williamyeh/wrk` の数、`alloc_ab.sh` の結果の表、`docs/artifacts/…` の参照 | 消す。数が要るなら `docs/perf/README.md` を指す |
| 開発の検証の台本 | `tools/k8s/*.sh`・`tools/grafana/test-dashboard.sh`・`tools/release/helm-kind-test.sh`・`render-icons.sh`・`bump-version.sh` の使い方、リリースの前の claude-security の回し方（`security.md:449-468`） | [F-341](F-341-user-docs-structure.md) で開発者向けの文書へ移す |
| 利用者が自分で回す台本 | `container.md:140` の `tools/release/image-smoke.sh`（自分でビルドしたイメージを確かめる） | 残す（ソースからビルドする利用者の手順。台本の名前を変えたらここも直す） |
| **残すもの** | 設定のキー・既定値・許す値・再起動が要るか、環境変数（`VEIL_ALLOC_*`・`MIMALLOC_ARENA_EAGER_COMMIT`・`VEIL_H3_*`）、メトリクス名、ログに出る文言、OS ごとの制約、エラーになる条件、使える GHSA の番号（スキャナが古い版を指摘したときの説明）、**API ライブラリの公開 API の名前**（`library*.md` の Rust の型・関数・マクロ、C の関数、Python の名前。利用者が書くコードの名前なので「内部の名前」ではない） | 残す（短くしてよい） |

## 進め方

1. [F-343](F-343-user-docs-lint.md) の検査を `--report` で回し、ファイルごとの数を出す。
2. ファイルの対（英・日）ごとに、この表の決まりで内容を直すコミットを作る（書き直す日本語の文は [F-342](F-342-japanese-guide-style.md)
   で決めた文体で書く）。その直後に、同じ対の残りの文末だけを直すコミット（F-342）を置く。後の回で同じ段落をもう一度開かない。
   英語版を先に直し、日本語版を同じ事実に揃える。
   - `features.md`・`platforms.md` のように 1〜2 行へ縮める文書は、縮める前に各箇条の設定のキーと条件を詳しいガイドで探し、
     無いものを先に移す（例: `features.md:62` の HTTP/3 で本文をストリーミングする条件〈HTTP/1.1 か h2c の `Proxy`・`buffering` が
     `full` でない・Proxy-Wasm が無い〉と、HTTP/3 のワーカーが上流の HTTP/1.1 の接続をプールして `max_idle_connections_per_host`・
     `idle_connection_timeout_secs` が効くこと → `protocols.md` の HTTP/3 の節。`platforms.md:15` の「Pulley はネイティブのコードを出さないので
     `wxallowed` のファイルシステムは要らない」→ `wasm.md` の Pulley の節）。
3. 見出しからチケット番号を外すときは、その見出しを指すリンクを同じ変更で直す（下の表）。外から URL で指される見出しは変えない
   （[F-339](F-339-v0120-user-docs-review.md) の表）。
4. `examples/config.toml` はキーの説明・既定値・許す値・再起動の要否を残し、番号と経緯だけを消す（`src/config/` と同期という
   AGENTS.md の決まりは変わらない）。コメントだけを直し、`cargo test --lib --features full shipped_config_toml_parses_and_validates`
   （`src/config/mod.rs:3208`。CI では `ci.yml` の `cargo test --lib`）で確かめる。`packaging/defaults/` は既定の設定とページの正本で、
   `render-defaults.sh` はそこから入手経路ごとの設定を作る側（`examples/config.toml` は読まない）。`packaging/defaults/` を触ったとき
   （チケット番号は `www/index.html` の HTML のコメントに 2 つ）だけ `render-defaults.sh --check` を通す。
5. ファイルの対の内容のコミットの時点で、`--report` の検査 1（番号）・5（`docs/artifacts/`・`docs/backlog/`）が 0、検査 8（経緯）が許可リストの外で
   0 になったことを確かめる。

## ファイルごとの対象

番号は `git grep` で数えた行（英。日本語版は同じ節の対応する行）。「残す事実」は、消す・縮める文の中にあって、利用者に要るもの
（外部の指摘の案はこのいくつかを落としていた。下の「当てないもの」）。誤りの直しは B-505、移す・まとめるのは F-341。

| ファイル（英・日） | 番号 | 消す・書き換える主なもの | 残す事実 |
|---|---|---|---|
| `features.md` | 38・38 | 全ての箇条の番号。Performance の節（`:47-62`）の内部の実装の説明（1,000 字を超える箇条はファイル全体で 11。`:47-62` に 9、ほかに `:13`・`:18`。最大は `:62` の 3,657 字）、開発機のカーネルの版（`:13`）、`config::load_backend runs on every request`（`:59`、古い）。1 機能 1〜2 行と、詳しい節へのリンクにする | 既定で無効・明示して使うもの（kTLS は `ktls_enabled = false`、拡張 CONNECT は `enable_connect_protocol = false`、静的配信のキャッシュ 2 つは既定で無効）。FreeBSD のソフトウェアの kTLS は遅い。0-RTT の要求はハンドシェイクの後に処理する。GSO/GRO は Linux だけ。pacing は謳わない（送出時刻を守らない）。`VEIL_H3_BUFRING=1`（実験的。ここと `examples/config.toml:1442` にしか無いので、`protocols.md` の `VEIL_H3_MULTISHOT` の隣へ移す） |
| `platforms.md` | 34・36 | 表のセル（NetBSD の行が 2,664 字）、`src/…` のパス（`:12-13,18`）、関数名（`:16,91`）、実機の確認の記録（`:16-18`）、`build.rs` の cfg（`:20-22`）、`docs/backlog`（`:32,39,58-59`。`:39` は B-49 を未解決と書くが解消済み）と `docs/artifacts`（`:60,100`）への参照、表の下の箇条（`:75-100`）。`:5` の見出しは番号を外すと題と同じ名前になる | OS ごとのセキュリティのキー（`enable_capsicum`・`capsicum_capability_mode`・`jail_name`・`enable_pledge`・`enable_unveil`・`chroot_dir`・`enable_sandbox_macos`・`enable_job_object_windows`）。NetBSD は syscall を絞れず、起動時にログで知らせる。Proxy-Wasm は OpenBSD・NetBSD（全アーキ）と FreeBSD aarch64 で Pulley（JIT より遅い）。NetBSD で自分で作ったバイナリには `paxctl +m` が要る（パッケージ・リリースの台本は付ける）。FreeBSD: ハードウェアのオフロードの無い kTLS は遅い、`--features aio` は勧めない（小さい応答で遅く、HTTP/2 で止まる）。Windows: HTTP/3 はリスナーごとに 1 ワーカー、TCP のワーカーは 1 本の `SO_EXCLUSIVEADDRUSE` のリスナーを分け合う。capsicum の下の再読み込みの制約（`running.md:371-377` へリンク）。入手経路（BSD は VM の中のネイティブビルド、macOS・Windows は `build-cross.sh`） |
| `performance.md` | 18・11 | メモリの表（`:27-41`）の v0.7.0 の列と見出しの番号（v0.8.0 の列は「目安〈v0.8.0 で計測、1 ワーカーの TLS のコンテナ〉」として残すか測り直す。下の C-06 の行と同じ）、アロケータの A/B の結果（`:76-104`、F-341 で縮める）、B-76 の注記（`:121-126`）、計測のハーネス（`:384-423`、F-341 で testing.md へ）、`cpu_affinity` の「Earlier versions always did this.」（`:203-204`、まだ出していない変更。v0.12.0 のリリースノートへ） | 環境変数（`VEIL_ALLOC_PURGE_DELAY_MS`・`VEIL_ALLOC_DIRTY_MAX_MB`・`VEIL_ALLOC_SEGMENT_CACHE`、既定 1000・16・8。`MIMALLOC_ARENA_EAGER_COMMIT`・`MIMALLOC_PURGE_DELAY`、FreeBSD の `MALLOC_CONF`・`/etc/malloc.conf`）。メトリクス（`veil_allocator_bytes`・`veil_allocator_count`）。プラットフォームごとのアロケータの表（`:45-52`）と、アイドル時（1 秒）の返却。キープアライブ待ちの接続は読み取りバッファを持たない（64KB はデータが届いてから借り、蓄積は 8KB から）、スレッドのプールは 64 件まで、`keepalive_direct_read_ms`（既定 20ms）、サイズの目安（64MB のコンテナで待機 600 + 活動 400 の TLS 接続）と `max_concurrent_connections`。CBPF はカーネルで動く classic BPF |
| `configuration.md` | 10・11 | `:40` の「(the default of earlier versions)」（まだ出していない変更）、`:44,49,56,101,129,253-254,366,420` の番号、計測の値（`:82` の 6.7%、`:90` の +8–20%・+4–6%、`:94` の 10–20%、`:101` の 3.2x・37%・p99 11 → 14 ms〈番号の F-151 だけを外すと「measured a 3.2x throughput swing」が残る〉、`:211` の 5-10%、`:216` の 60-67%、`:254-257` の 0.51→1.09）、`:174` の「(pre-v0.8.0 behavior)」、`:395-398` の経緯 | `cc_algorithm` の選び方（veil は pacing の送出時刻を守らないので bbr 系は再送が増える。`bbr`・`bbr2`・`bbr2_gcongestion` は同じ実装）。`static_file_cache` の圧縮結果は本体の無効化と一緒に捨て、TTL も同じ。`recv_drain_max` は reactor（Windows を含む）だけで、io_uring は `mmsg_batch_size`。ハードウェアのオフロードの無い FreeBSD では `ktls_enabled = false`。`path_normalization = "off"` は生のパスで照合・転送する。旧キーからの移行の節（`:400-414`、旧キーは起動時のエラーになる）。v0.8.0 の既定の変更（1350→1452、bbr→cubic、64→1024）は docs/releases に無い（v0.9.0 から）ので、消すなら GitHub Releases の v0.8.0 を指す 1 文を移行の節に置く |
| `tls.md` | 14・14 | 番号、「Before F-183」の段落（`:198-202`）、計測の `williamyeh/wrk` の注（`:206-210`）、`:118` の monoio（B-505）、既定のビルドの説明（B-505） | チケット（`tickets`）が既定の理由（`cache` は `session_cache_size` 件までで、毎秒数千のハンドシェイクでは戻ったクライアントが再開できない）。`session_resumption`・`session_cache_size`・`tls13_tickets` を変えるには再起動が要る（証明書の再読み込みは起動時の方式を引き継ぐ。チケットの鍵は自動で回る）。TLS 1.2 のクライアントが多いなら `cache`。再読み込みの検知（mtime・dev+inode・サイズ、Kubernetes の `..data` の差し替え）と SIGHUP。鍵のゼロ化は HTTP/3 の PEM の写しだけ。capsicum の下の制約（`running.md:371-377`。B-505 で直した後の文。capability mode に入れないのは `[[l4]]` と HTTP/3 だけ） |
| `wasm.md` | 16・16 | 番号（`:375-378` の能力の表の `(F-133)` を含む）、「0.11.0 より前」の経緯（英 `:318`・`:326`・`:347-348`、日 `:300`・`:307`・`:325-326`。v0.11.0 のリリースノート〈`docs/releases/v0.11.0.md:38-45,78`〉にあるので消してよい。`fail_open` で前と同じ動きになることは設定の説明として残す） | AOT のキャッシュの名前（`<module>.wasm.<hash>.cwasm`、Pulley は `<module>.wasm.<hash>.pulley.cwasm`）。新しいキャッシュを書けた後に消すのは同じ種類で印の違うものだけ。旧名の `<module>.wasm.cwasm`・`<module>.wasm.pulley.cwasm` は読まず消さない（v0.12.0 のリリースノートへ。まだ出していない変更）。`.cwasm` のパスを明示できる。OpenBSD・NetBSD の警告の条件（B-505） |
| `routing.md` | 12・13 | 番号（`:32,279,314,316,413,419,470,611,848,939,1011`）、`:1011` の計画の番号 | TOML のルートに無く、メッシュにはあるもの（要求ごとのタイムアウト・条件付きの再試行・ミラー・遅延の注入）と、どこにも無いもの（ext_authz）の区別 |
| `security.md` | 6・6 | 番号、「before v0.10.0」（`:54,97`）と「These checks were added in v0.10.0.」（`:82-83`）（どれも v0.10.0 のリリースノートにある）、`:449-468` の監査の節（F-341 で移す） | 独自の seccomp のプロファイルには `openat2` と `faccessat2` の許可が要る（`:57-61`）。`openat2` が無いと静的配信のパスの解決が遅い経路になり、警告を 1 回出す（`src/cache/resolve.rs:14-20,38-40`）。`faccessat2` が無いと静的配信が失敗する（コードのコメント `src/security.rs:194` と日本語版の今の文は 404。書き直すときに今の結果を確かめる）。HTTP/3 の 0-RTT の扱い（`:406-413`）。vendoring の quiche で直した GHSA の番号（`GHSA-4fgf-9xrr-88gf`・`GHSA-4q5x-gp38-rfp4`。スキャナが版で指摘したときに利用者が判断できる） |
| `library.md` | 24・24 | `before F-202`・`Up to v0.7`、「## Platforms」（`:1507-1523`、日 `:1421-`）の確かめた記録の言い方（「checked … (F-203, 2026-10)」。OS と機能の表は残す）、「## Testing」（`:1525-1545`、日 `:1439-`。`library_e2e.sh` の回し方は開発者向けなので F-341 の 3 で `testing.md` へ移し、1 行のリンクにする）、`(before 0.12 they were cleared on every request)`（`:1316-1317`、日 `:1247`。まだ出していない変更なので F-339 のリリースノートの一覧へ写してから消す）、`docs/artifacts` への参照（`:1440,1462` は消す。`:823,1421` は台本の出力先なので「手元に書く」と書き換える）、性能の比較の表（`:1437-1481`。前の版の行を消し、最新の 1 組と `docs/perf/README.md` へのリンクにする。v0.11.0 の行を消すなら `:1495-1499` の倍率の文も直す）、GraphQL の注記（`:876-877`。案の文は `:852-858` の繰り返しで、「専用の feature は要らない」が veil-proxy-kit の `graphql` feature と紛らわしいので、注記を消すだけにする） | 公開 API の名前（Rust・C・Python）。見出しのアンカー（`#cargotoml`・`#grpc`。外から指される）。手書きの gRPC の登録は codec の引数を渡し、prost に直接依存する（`:971-972`）。依存先のプロジェクトに `[env]` は要らず、C のコンパイラ・CMake・libclang が要る（`:103-107`）。計測の条件と CPU µs/req の定義、`axum::serve` は 1 スレッドしか使わない（回避は per-core）、Python の `offload=True`・`offload=False`・`async def` の動きと GIL で直列になること、Python の生データへのリンク。`:773-774` の tag。この文書はライブラリの zip に入る（`assemble-lib-zip.sh:24-25`） |
| `mesh.md` | 7・7 | 計画の番号（`:50,146,170,172,174`）は「まだ無い」と書く。`:8` の番号。`:190-210` の検証の台本（F-341 で testing.md へ） | 上の routing.md と同じ区別。必要とするリスナーは拒否する（`:170`）。確かめた版（Istio 1.31.1・Linkerd edge-26.10.1。`:50`）、対応の状況（`:106`）、性能の要点（`:178`） |
| `migration-nginx.md` | 4・4 | `:98,99,123` の計画の番号、`:110` の B-494 | `proxy_cache` は「メモリだけ（全ルートで共有する 100MB。ディスクの設定は効かない）、全クライアントのプロトコルと上流」。`auth_request` は「ext_authz は無い」。`proxy_next_upstream` の条件付き再試行はメッシュにある |
| `migration-envoy.md` | 6・6 | `:54-56,66,71,73` の計画の番号 | 同上 |
| `compression-cache.md` | 1・1 | `:275` の B-494 | `disk_path`・`max_disk_size`・`memory_threshold` は効かず、ルートの `max_memory_size` は 1 応答の上限 |
| `building.md` | 10・11 | `:102-116` の番号、`:103-106` の `AWS_LC_SYS_NO_PREFIX`（F-341 で消す）、`:144-151,168-201`（F-341 で移す・縮める） | 依存（cmake・libclang・C のコンパイラは常に、Linux 以外は C++ も、nasm は Windows x86_64 だけ。B-505）。feature セットの一覧（今は引用の中の箇条書き。箇条書きのまま番号を外す。外部の指摘 C-04 の「表にまとめる」案は当てない〈表にするなら `Cargo.toml` の `[features]` と揃える〉）と、セットの事実（`full-container`・`alloc-stats`、セットごとのアロケータ、アロケータは排他で優先は veil-alloc > mimalloc > jemalloc〈`:117`〉、BSD のセットはアーキテクチャに依らない、OpenBSD・NetBSD と FreeBSD aarch64 の Proxy-Wasm は Pulley で動く〈1 行と `wasm.md` へのリンク。vendoring の名前は書かない。F-341 の 2〉）。kTLS は TCP の TLS にだけ効く（`:118` の「HTTP/3 と kTLS は併用できない」は、両方を有効にしても QUIC に kTLS が効かないだけなので、この形に直す）。アイコンの表（`:123-134`）・RC の探し方・`VEIL_REQUIRE_WIN_RESOURCES=1`（`:136-142`）。AWS_LC の注記を消すときに「cargo はリポジトリの中で実行する（親のディレクトリから `--manifest-path` で呼ぶと `.cargo/config.toml` の `[env]` が効かず、リンクで失敗する）」の 1 文を足す |
| `protocols.md` | 9・9 | 番号（`:14,128,172-175,247-248,266`）、`:14` の HPACK の実装（4-bit の LUT・256 状態・16 KiB の表）と計測（「release microbench ~12× vs the prior linear decoder」、日「旧線形デコーダ比約 12 倍」） | `VEIL_H3_MULTISHOT=0`（`:249`）。HPACK の復号は EOS のパディングを検査し、不正な入力でパニックしない（`:14`） |
| `running.md` | 5・5 | 番号（`:230,367-371`） | 0.8.x から上げるときの設定の置き場所（`:99`）。capsicum の下の制約（`:371-377`） |
| `observability.md`・`admin-api.md`・`vds.md`・`l4-proxy.md`・`load-balancing.md`・`kubernetes.md` | 2・1・3・4・1・1 | 番号、「before v0.10.0」（`admin-api.md:103`・`observability.md:170`）、`observability.md:122-` の Grafana の検証と `kubernetes.md:42` の `helm-kind-test.sh`（F-341） | `kubernetes.md:4` の `appProtocol` を付けない注意（Linkerd が h2c を壊す）。`forwarded_headers = "passthrough"` の意味。Helm の `grafanaDashboard.enabled`（`observability.md:119-120`）。`vds.md` の `tools/vds` は利用者が使う参照用のコントロールプレーンなので、開発の台本として消さない |
| `testing.md` | 1・7 | 番号（コントリビュータ向けなので、内部のパス・台本の名前は残す） | — |
| `SECURITY.md` | 8 | `:7-50` の検査の説明（F-341 で移す） | 脆弱性の報告の窓口と方針 |
| `examples/config.toml` | 136 | 番号と版の経緯（`v0.8.0 で …`・`以前は …`・`F-159 以前は …`）。特定の機械・計測の注記の数と環境（`:356-366` の 26% 低下・0.51 → 1.09〈FreeBSD 14.3 aarch64〉、`:500` の 5-10%、`:575`・`:2100` の 60〜67%、`:1408` の +8〜20%・+4〜6%、`:1459` の 3.2 倍、`:1464` の 37%・p99）。結論（ハードウェアのオフロードの無い FreeBSD では `ktls_enabled = false` 等）は残す | キーの説明・既定値・許す値・再起動の要否、理由の説明（`cc_algorithm` の pacing、`recv_drain_max` ↔ `mmsg_batch_size` の指し合い、GSO の既定の理由）。`src/config/` との同期 |
| `contrib/config/config.toml` | 31 | F-341 の 7 で決める（消すなら対象外） | — |

### ガイドの外の利用者向けの文書（F-339 の決めること 5。2026-11-27 に利用者が決めた）

- F-339 の決めること 5 の表の文書（`docker/README.md`・`deploy/kubernetes/README.md`・例の README・例の設定とマニフェスト・Helm・
  サービスの台本と見本・`packaging/bsd/ports/README.md`・`crates/veil-python/docs/async.md`、ライブラリの zip の `rust/README.md` を作る
  `packaging/scripts/assemble-lib-zip.sh` の heredoc）にも、上の決まり（番号・経緯・内部を除き、運用の事実は残す）を当てる。構成と言語は変えない。
- C の README 2 本（`crates/veil-capi/README.md`・`crates/veil-capi-helpers/README.md`。今は日本語だけ）は英語に書き直し（番号・経緯・
  内部を除く。事実は今のコード〈`crates/veil-capi*/`・`include/`〉で確かめる）、日本語版を `README.ja.md` として用意する（英日の冒頭に
  互いへのリンク）。ライブラリの zip には英語版を今の名前（`c/README.md`・`c/README-kit.md`）で、日本語版を `c/README.ja.md`・
  `c/README-kit.ja.md` として入れる（`assemble-lib-zip.sh`）。英語版に日本語が入っていないことを `tools/release/check-docs.sh --python`
  の検査（Python の README と同じ形）でも見る。

## 外部の指摘の案のうち、そのまま当てないもの

指摘の「変更後」の文は、縮めるときに事実を落としたり、誤りを足したりしているものがある。下の通りに直して当てる
（行番号・数の誤りは [B-505](../bugs/B-505-user-docs-factual-errors.md) の「当てないもの」と同じく、今の main で数え直した値を使う）。

| 指摘 | 案の問題 | 当てる形 |
|---|---|---|
| C-01 `proxy_cache` | 「memory and disk」「HTTP/1.1 clients and `http://` upstreams only」は 2 点とも誤り（B-505） | 「memory only (one 100 MB cache shared by all routes; disk settings have no effect), every client protocol and upstream」 |
| C-01 `auth_request` | 「ext_authz is not supported on TOML routes」はメッシュなら使えるように読める（どこにも無い。`mesh.md:170`） | 「ext_authz is not supported」 |
| C-01 `proxy_next_upstream` | 「on TOML routes」を落としている（条件付きの再試行はメッシュにある。`mesh.md:173-174`） | 「TOML のルートには無い（メッシュにはある）」を残す |
| C-02 kTLS | 「for lower CPU usage」は FreeBSD のソフトウェアの kTLS では逆。「FreeBSD 13.0+」はコードで確かめられない（14.3 で確かめた） | 既定は無効、ハードウェアのオフロードの無い FreeBSD では無効のまま、を残す。版は書かない |
| C-02 HTTP/3 | 「0-RTT handshake support」は誤り（今の `:13` の「0-RTT connection establishment」も同じ。B-505）。「GSO/GRO batching」は Linux だけ。「configurable pacing」は設定はあるが送出時刻を守らない | 0-RTT は B-505 の通り。GSO/GRO に「Linux」と書く。pacing は書かない |
| C-02 アロケータ | 「tuned system/mimalloc allocators on other targets」は言い過ぎ（OpenBSD・NetBSD・macOS は調整しない。FreeBSD は libc の jemalloc を `malloc_conf` で調整） | 「unix の full は veil 専用のアロケータ、他はプラットフォームごと（表へのリンク）。アイドル時に OS へ返す」 |
| C-02 WebSocket | 拡張 CONNECT（RFC 8441）が既定で無効なことが無い | `enable_connect_protocol = false` が既定で、上流は HTTP/1.1、を書く |
| C-03 kTLS | 「FreeBSD では大きな応答で kTLS を有効にしない」は条件が違う | 「ハードウェアのオフロードの無い FreeBSD ではソフトウェアの kTLS を無効のまま（既定）にする」 |
| C-03 `paxctl` | 「handled automatically by pkgsrc and release scripts」は、NetBSD 以外のホストで `build-bsd.sh` を回すと付かない（NOTE だけ） | 「自分で作った・コピーしたバイナリには `paxctl +m` が要る」 |
| C-06 mimalloc | 「arenas are not eagerly committed by default」は Linux の既定の feature のビルドだけ（Windows の mimalloc・unix の full の veil-alloc は対象外） | 対象のビルドを書く |
| C-06 CBPF | 「in-process BPF selection program」は誤り（カーネルで動く classic BPF）。集約が有効な間は効かないことが無い（B-505） | 「カーネルの SO_REUSEPORT のグループに付ける classic BPF」と、効く範囲（HTTP の TCP リスナーでは接続の集約〈既定 true〉が有効な間は集約のプログラムが代わる。効くのは `concentrate_connections = false` のとき・`[[l4]]` のリスナー・集約のプログラムを付けられなかったとき。B-505） |
| C-06 メモリの表 | v0.8.0 の計測値を版なしで「Typical」とすると根拠が古いまま | v0.7.0 の列は消し、v0.8.0 の列を「目安〈v0.8.0 で計測〉」として残すか、測り直す（`docs/perf/README.md` に同じ計測は無い。上の `performance.md` の行と同じ） |
| C-07 `cc_algorithm` | 選び方の指針まで消す | 上の表の「残す事実」 |
| C-07 `static_file_cache` | 「本体の無効化に連動して捨てる」「TTL も同じ」を落とす（古い圧縮結果を返さない保証） | 残す |
| C-07 `recv_drain_max` | 対象の列挙に Windows（reactor）が無い（今の文も同じ） | Windows を足す |
| C-08 鍵のゼロ化 | 「private-key plaintext is zeroed … once all workers have updated」を 3 つのプロトコルへ広げる（ゼロ化するのは HTTP/3 の PEM の写しだけ。`src/tls_reload.rs:215-277`） | HTTP/3 に限る |
| C-08 capsicum | 「works under … FreeBSD capsicum capability mode」は HTTP/1.1・HTTP/2 だけ（B-505） | 限る |
| C-08 AOT | Pulley の `.pulley.cwasm` を落とす。「the previous one is removed」で消えるのは同じ種類で印の違うものだけ。旧名の注意は v0.12.0 で初めて関係する | 上の表の「残す事実」。旧名の注意は v0.12.0 のリリースノートへ |
| C-08 「Before F-183」 | 段落ごと消すと、`tickets` が既定である理由も消える | 理由の 1 文を残す |
| C-05 `openat2`（`security.md:57-61`） | 「openat2 が無いと毎回 `canonicalize()`」は不正確（Gemini の ans-01）。`open_file_cache` が当たれば解決しない。外れたとき（キャッシュが無効なら毎回）、offload のスレッドで `canonicalize()` と 1 段ずつの `openat(O_NOFOLLOW)` に戻り、Linux のワーカーの上で済ませる速い経路も使えない（`src/cache/resolve.rs:14-17,188-230`） | 「独自の seccomp のプロファイルには `openat2` と `faccessat2` の許可を入れる。`openat2` が無いと静的配信のパスの解決が遅い経路になる（警告を 1 回出す）。`faccessat2` が無いと静的配信が失敗する」（後者は今の結果を確かめてから書く）。`v0.8.0` と B-154 の経緯は消す |
| C-05 `forwarded_headers` | 「restores the old pass-through」を消すときに設定値まで消さない | `forwarded_headers = "passthrough"` の意味（受けた転送ヘッダをそのまま送り、`X-Forwarded-For` にクライアントの IP も足さない。`src/config/net_policy.rs:547-548`、`src/proxy/mod.rs:650-652`）と、既定の `append`（信頼しない送信元の転送ヘッダを捨て、クライアントの IP を入れる）を残す |
| C-04 cmake・nasm | 案の「The default build without http3 does not require cmake.」と「cmake and nasm must be installed」は誤り（B-505）。libclang が抜ける | cmake・libclang は常に、nasm は Windows x86_64 だけ |
| C-09 WebSocket | 「受け付けて無視する」だけにすると、不正な `websocket_poll_mode` がエラーになることが消える | エラーになることを足す（B-505） |
| C-09 `vds.md` | `tools/vds` を開発の台本として消すと、利用者が使う参照用のコントロールプレーンの案内が消える | 残す |
| C-10 `SECURITY.md` | リンクだけに書き換えると、対応の流れ（5 段階）・例外の基準・定期実行のコマンドが消える（`tools/container_security/README.md:327,372` が逆に SECURITY.md を指す） | F-341 の 6 の順で先に移す |
| C-11 gRPC | 案の文は `:916-918` の繰り返しで、手書きの登録に codec の引数と prost への直接の依存が要ることを落とす | 残す |
| C-12 | リンクだけの案にすると routing.md にしか無いキーと既定値が消える | F-341 の 1 で先に移す |
| C-13 AWS_LC | 全部消すと `library.md:103-107`（依存先に `[env]` は要らない・C のコンパイラ・CMake・libclang）まで消える | `library.md:103-107` は残す |
| C-13 `VEIL_H3_BUFRING` | 消すのではなく、`protocols.md` へ移す（今は `protocols.md` に無い） | F-341 の 2 |
| C-15 | 経緯の文に今も有効な事実（既定値・推奨値・FreeBSD の kTLS・`allow_security_failures` は開発用）が入っている | 事実を残して経緯だけ消す。直すのはコメントだけ（TOML として壊さない） |

## 見出しのアンカーの付け替え

チケット番号を含む見出しは英日で 22 個（2026-11-27、main）。番号を外した後のアンカーは GitHub の規則で計算した。外から指すもの
（リリースノート・コード・パッケージ）は無い（F-339 の表）ので `<a id>` は置かない。文書の中のリンク 12 本を同じ変更で直す
（外部の指摘の C-01 の表と同じ 12 本）。F-341 で足したリンク（`performance.md#memory-allocators-f-183` を指す一本化のリンク等）も
同じ変更で直す。表に頼らず、見出しを変えたら F-343 のアンカーの検査で全部を見る。

| 見出し（英 / 日） | 今のアンカー | 外した後 | 指しているリンク |
|---|---|---|---|
| `performance.md:43` Memory Allocators (F-183) | `#memory-allocators-f-183` | `#memory-allocators` | `building.md:116`・`features.md:14`・`library.md:1128`・`performance.md:40` |
| `ja/performance.md:43` メモリアロケータ（F-183） | `#メモリアロケータf-183` | `#メモリアロケータ` | `ja/building.md:123`・`ja/features.md:14`・`ja/library.md:1072` |
| `routing.md:939` Per-Route Traffic Control (F-219) | `#per-route-traffic-control-f-219` | `#per-route-traffic-control` | `load-balancing.md:101` |
| `ja/routing.md:924` ルート単位のトラフィック制御（F-219） | `#ルート単位のトラフィック制御f-219` | `#ルート単位のトラフィック制御` | `ja/load-balancing.md:101` |
| `wasm.md:74` Plugin Configuration (F-148) | `#plugin-configuration-f-148` | `#plugin-configuration` | `routing.md:292` |
| `ja/wasm.md:74` プラグイン設定の記述方法（F-148） | `#プラグイン設定の記述方法f-148` | `#プラグイン設定の記述方法` | `ja/routing.md:292` |
| `tls.md:212` Client Certificates and Upstream mTLS (F-217) | `#client-certificates-and-upstream-mtls-f-217` | `#client-certificates-and-upstream-mtls` | `migration-nginx.md:61` |
| 残り 15 個（`performance.md:27,315`・`platforms.md:5`・`security.md:159,449`・`tls.md:175`・`observability.md:354` と日本語版） | — | — | 無し |

- `platforms.md:5`・`ja/platforms.md:5` の「Platform Support & Runtime Backends (F-120 / F-125)」は、番号を外すと 1 行目の題と同じ見出しになる
  （アンカーが `-1` 付きになる）。見出しを消して題の下の本文にするか、別の名前（例: 「Support matrix」）にする。
- `security.md:449`「Security Audit (F-236)」は F-341 で節ごと移す（残す見出しは「組み込みの要求・プロトコルの防御」）。

## 受け入れ条件

- F-343 の検査で、利用者向けの文書（`README.md`・`docs/readme/`・`SECURITY.md`・`docs/guide/`・`examples/config.toml`、F-339 の決めること 5 の
  文書と C の README の英日）のチケット番号が 0、リンクとアンカーの切れが 0（`contrib/config/config.toml` は F-341 で消す）。
- 「残すもの」の事実が消えていない（Gemini が差分で確かめる）。
- `check-guide-configs.py`（全体の設定の例を持つ文書。今は移行ガイドの英日。Docker が要るので、CI か Docker を使える機械で回す）と
  `cargo test --lib --features full shipped_config_toml_parses_and_validates` が通る。断片の例は F-339 の決まり 8 の通りキーと置き場所を
  確かめる（F-343 の検査 6 の報告を使う）。`packaging/defaults/` を触ったときだけ `render-defaults.sh --check` も通す。

## 関連

- 親: [F-339](F-339-v0120-user-docs-review.md)、同じ回に行う: [F-342](F-342-japanese-guide-style.md)、検査: [F-343](F-343-user-docs-lint.md)
- AGENTS.md のコーディング規約（利用者に見える文字列にチケット番号を入れない）、[F-241](F-241-docsrs-english-only.md)・[F-242](F-242-english-only-log-messages.md)
