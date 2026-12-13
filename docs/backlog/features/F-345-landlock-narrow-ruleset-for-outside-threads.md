# F-345: Landlock の外に残すスレッド（設定と証明書のリロード・ACME の発行）に、専用の狭い ruleset を掛ける

**状態: 未着手（2026-12-06 起票。[B-514](../bugs/B-514-landlock-outside-threads-offload-pool.md) の改修案から。[B-508](../bugs/B-508-landlock-cert-dir-note-unverified.md) の確かめで、リロードのスレッドに全体の ruleset を掛ける案は採らないと決めた。2026-12-13 に下の「調査」を足した。実装はまだ）**

## 背景

- 設定・証明書のリロード、VDS、ACME の発行のスレッドは Landlock の外（seccomp だけ）で動く（[B-219](../bugs/B-219-seccomp-landlock-worker-threads-only.md)）。
  これらのスレッドが乗っ取られると、Landlock の守りが効かない。
- 全体の ruleset を掛けると、証明書のディレクトリを許可に入れないとリロードが失敗し続け、入れるとワーカーにも鍵が見える。
  そこで、これらのスレッドだけに、必要なものだけを許す狭い ruleset を掛ける。

## 案

- 証明書のリロード: 証明書・鍵・`client_ca` の置き場所のディレクトリを読み取り専用で許す。Kubernetes の Secret の `..data` の付け替えが
  あるので、ファイル単位ではなくディレクトリ単位の規則にする。
- ACME の発行: 上に加えて、証明書のディレクトリと `storage_dir` の書き込み（一時ファイルの作成・`rename`・`chmod`）を許す。
- ruleset の作成（`landlock_create_ruleset`・`landlock_add_rule`）は seccomp の許可に無いので、seccomp を掛ける前に main が作り、
  各スレッドが `landlock_restrict_self` で自分に掛ける（B-514 のプールの形と同じ）。

## 決めること・未解決

- 設定のリロードのスレッドは、設定が指す任意のパス（ルートのファイル・証明書・Proxy-Wasm のモジュール・認証のファイル等）を読む。
  リロードのたびに読むパスが変わるので、起動時に作る ruleset では足りない。リロードごとに作り直せるか、設定のリロードは外のままにするか。
- VDS（ファイルの監視・gRPC）のスレッドが読み書きするもの。
- 降格後の利用者の権限との関係、`auto_reload` の `stat` と、リロード・ACME が作る一時ファイルの置き場所。
- 効果（外のスレッドを乗っ取られたときに読める範囲）と、設定の複雑さ・起動時の失敗のしやすさの比較。

## 調査（2026-12-13）

fix/v0120-startup-sandbox（基点 59064655 に B-597・B-607・F-344 を当てた木。行番号はその木のもの）でコードを読んだ。実行しての確かめはしていない
（「確かめていない」と書いたものを除き、どれもコードの読み）。

### 前提

- Landlock はスレッドごと（TSYNC が無い）。`landlock_restrict_self` を呼んだスレッドと、その後にそのスレッドが作るスレッドにだけ
  掛かる。main は `apply_security_restrictions`（`src/entry.rs:1061` → `apply_landlock` `src/security.rs:1031`、
  `landlock_restrict_self` は `src/security.rs:1699`）で自分に掛け、seccomp は同じ関数の中で TSYNC で全スレッドに掛ける
  （`src/security.rs:1044`、TSYNC は `:1090-1098`）。それより前に作ったスレッドは、自分で `landlock_restrict_current_thread`
  （`src/security.rs:1724-1750`）を呼ばない限り外にいる。呼ぶのは今、ヘルスチェック（`src/server.rs:768`）・Proxy-Wasm の tick
  （`:596`）と gRPC（`:725`）・offload の FS のプール（`src/runtime/offload.rs:82`、ジョブごと）・`veil-wasm-epoch`
  （`src/wasm/metering.rs:585`）・`veil-fswatch`（`src/cache/watch.rs:656`）だけ。
- seccomp の許可（`src/security.rs:189`・`:350`・`:498`・`:651`）は `landlock_restrict_self`（446）だけで、
  `landlock_create_ruleset`（444）・`landlock_add_rule`（445）は無い。スレッドごとの ruleset は、seccomp を掛ける前
  （`src/entry.rs:1061` より前か、`apply_security_restrictions` の中の Landlock と seccomp の間）に作っておくしかない。
  起動の後で作り直すことはできない（リロードごとに作り直す案は seccomp を緩めないと成り立たない）。
- 2 つ目の ruleset を同じスレッドに掛けると、許可は両方の共通部分になる（狭めるだけ）。スレッドが自分の許可を広げる手段は無い。
- Landlock が見ないもの（カーネルの仕様。ここでは試していない）: `stat`・`lstat`・`readlink`・`canonicalize`・`chmod`・`fsync`・
  `O_PATH` の open。ディレクトリを `O_RDONLY` で開く（dirfd・`read_dir`）には `READ_DIR` が要る。

### スレッドごとの事実

| スレッド | 作る所（誰が・サンドボックスの前か後か） | 読むもの / 書くもの | 起動で決まるか | ネットワークの入力 | 狭い ruleset に要るもの |
|---|---|---|---|---|---|
| ログ（ftlog の `logger`） | ftlog の `try_init`（`src/logging.rs:816`）。main が `src/entry.rs:236` で、前 | 書く: `[logging] app_file_path`・`error_file_path` の日付付きのファイル（`open_log_append` `src/logging.rs:677-686`。日の替わりの `DailyFile::roll` `:598-616` がこのスレッドで開く）。rename・unlink・mkdir は無い | 決まる（リロードは `[logging]` を変えない） | 無い（メモリの文を整形して書くだけ） | 2 つの親ディレクトリの `WRITE_FILE`・`MAKE_REG`（今も全体の書き込みの許可に足している。`src/entry.rs:1013-1014`） |
| シグナル（`veil-signal`） | `setup_signal_handler`（`src/server.rs:91-104`）。main が `src/entry.rs:645` で、前（B-597 で VDS の待ちの前へ移した） | 無い（signal-hook の self-pipe。SIGHUP は印を立てるだけ `src/server.rs:123`・`:130`） | 決まる（空） | 無い | 何も許さない（`signals.forever()` で寝ているので、ループの頭で掛ける形は使えない。作るときに掛ける） |
| 設定のリロード（名前無し） | `spawn_reload_thread`（`src/server.rs:143-144`）。main が `src/entry.rs:715` で、前 | 読む: 設定のファイル（`src/config/loaded.rs:409`・`:436`）、`[tls_client] ca` の PEM（`src/trust_store.rs:267`・`:302`）、上流の mTLS（`src/upstream_tls.rs:132`・`:261`・`:265`）、`jwks_path`（`src/route_traffic.rs:903`）、File のルート（`metadata` `src/config/loaded.rs:2076`、`mode = "memory"` は本体と圧縮済みの兄弟まで読む `:2123`・`:2135`）、静的配信のルートの dirfd の開き直し（`src/cache/resolve.rs:831-852`）、`watch` の inotify（`src/cache/watch.rs:578-650`）、Proxy-Wasm のモジュール・AOT のキャッシュ・`data_files`（`src/wasm/registry.rs:288`・`:310`・`:377`）。書く: AOT のキャッシュ（一時ファイル + rename `src/wasm/registry.rs:414-420`、古いキャッシュの unlink `:489-500`）。待ち受けの作り直し・UDS の作成は無い | 決まらない（リロードのたびに設定と VDS のオーバーレイが変える） | 直接は無い（ローカルのファイル。ただし VDS のオーバーレイ〈制御プレーンから来た値〉も合成する） | 設定が指す全部のパスのディレクトリの読み取り。起動時には分からない |
| 証明書のリロード（名前無し） | `src/server.rs:203`。main が `src/entry.rs:572` で、前 | 読む: `[tls] cert_path`・`key_path`（`src/tls_reload.rs:94-120` の stat、`src/config/tls_server.rs:97-98`）、`client_ca`（`:310`）、HTTP/3 用に同じ 2 つ（`src/tls_reload.rs:518-519`。ワーカーへはメモリで渡す `:323-347`）。書くものは無い | 決まる（`src/entry.rs:548-549`、`client_ca` は `src/config/tls_server.rs:269`。設定のリロードは `[tls]` を変えない `src/config/loaded.rs:286`） | 無い（ローカルの PEM。ACME が CA の応答から書いたものもある） | 3 つのファイルのディレクトリの `READ_FILE`（Kubernetes の `..data` の付け替えがあるのでディレクトリ単位。certbot の `live/`→`archive/` のようなリンクは先のディレクトリも要る） |
| VDS（`veil-vds`） | gRPC は `src/vds.rs:414`、REST は `:446`。main が `src/entry.rs:651` で、前 | 設定のリロードと同じ全部（`apply_snapshot` → `reload_config` `src/vds.rs:715`）、`token_file`（REST は要求ごと `src/vds.rs:526`、gRPC はセッションごと `src/vds_grpc.rs:303`）、gRPC の mTLS の CA・証明書・鍵（`src/vds_grpc.rs:147-153` → `src/ctrl_http.rs:95`・`:113-114`。REST は main が前に読む `src/vds.rs:435`） | `[vds]` の値は決まる（`src/vds.rs:390`）。リロードが読むパスは制御プレーンが決める（ルート・upstream は素通し `src/vds.rs:176-227`） | ある: 制御プレーン（REST は HTTP/1.1 `src/ctrl_http.rs:265` + JSON `src/vds.rs:687`、gRPC は HTTP/2・HPACK・protobuf `src/vds_grpc.rs:163` の中）。その後 JSON → TOML → 設定の解析 | 設定のリロードの全部 + `token_file` + mTLS のファイル。REST は名前解決を自分で行う（`src/ctrl_http.rs:169-173`）ので `/etc/resolv.conf` 等も。gRPC の名前解決は offload のプール（中） |
| ACME の発行（`veil-acme`） | `src/acme/mod.rs:229`。main が `src/entry.rs:948` で（特権の降格の後、Landlock の前） | 読む: `storage_dir` の `placeholder`（stat `:509`）・`account.key`（`:518`）、`cert_path`（`:492`）、`directory_ca_cert`（`:527`）。書く: `write_atomic`（`:383-406`。無ければ mkdir `:284`、一時ファイルを `O_CREAT|O_EXCL|O_NOFOLLOW` で作り `:416-461`、同じディレクトリの中で rename `:401`）で `key_path`・`cert_path`（`:542-543`）・`account.key`（`:522`）、`placeholder` の unlink（`:544`・`:553`）。chmod は無い（作るときのモード） | 決まる（`STATE` は `bootstrap` で 1 回 `src/acme/mod.rs:185`） | ある: ACME の CA（HTTP/1.1・JSON `src/acme/client.rs:33-202`、PEM の鎖、手書きの DER の読み `src/acme/x509.rs`）。CA の名前も自分で引く（`src/ctrl_http.rs:171`） | 証明書・鍵のディレクトリと `storage_dir` の `READ_FILE`・`WRITE_FILE`・`MAKE_REG`・`REMOVE_FILE`（ディレクトリが消されることがあるなら親の `MAKE_DIR`）、`directory_ca_cert` の `READ_FILE`、名前解決のファイル |
| HTTP-01 の応答（`veil-acme-http01`・`veil-acme-conn`） | `src/acme/challenge.rs:110`・`:128`。`src/entry.rs:1108` で、後 | 無い（トークンはメモリ `src/acme/challenge.rs:17-38`） | — | ある（インターネットの誰からでも HTTP） | 既に中（B-514） |
| キャッシュの掃除（名前無し） | `src/server.rs:491`。main が `src/entry.rs:723` で、前 | 本番では無い（ディスクの層は試験だけ。`src/cache/manager.rs:106`・`:408-415`、F-355） | 決まる（空） | 無い | 何も許さない、または全体の ruleset をループの頭で（500 ms ごと。ヘルスチェック `src/server.rs:768` と同じ形） |
| アクセスログの書き手（`access-log-writer`） | `src/access_log.rs:288`。起動は main が `src/entry.rs:711` で、前。リロードのたびに設定のリロードのスレッドが作り直す（`src/server.rs:169` → `src/access_log.rs:444`）ので、Landlock の後でも外 | 書く: `[access_log] file_path`（作成・追記 `src/access_log.rs:485-495`、開けなければ標準出力 `:522-534`） | 決まらない（リロードで変わる。全体の書き込みの許可に入るのは起動時のディレクトリだけ `src/entry.rs:1016`） | 無い（ワーカーが作った内部の記録を整形する。中身にクライアントの文字列はある `src/access_log.rs:680`） | 今のファイルのディレクトリの `WRITE_FILE`・`MAKE_REG` |
| OpenTelemetry の送り手（`otel-exporter`） | `src/otel.rs:176`（`init_global` `:107-128`）。main が `src/entry.rs:524` で、前 | 無い | 決まる | 無い（POST を書くだけで応答を読まない `src/otel.rs:319-333`）。名前は自分で引く（`TcpStream::connect` `:319`） | 名前解決のファイルだけ（IP で書けば何も要らない） |
| Proxy-Wasm のコンパイルの並列のプール（rayon） | wasmtime の `parallel-compilation`（`Cargo.toml` の wasmtime の features、`third_party/wasmtime/src/engine.rs:174-186`）。最初にコンパイルしたスレッド（起動の `load_config` の main、またはリロード・VDS のスレッド）が作る | 無い（メモリでコンパイルするだけ。実行しての確かめはしていない） | — | 無い | 何も許さない |

補足:

- 設定のリロード・VDS は、ワーカーの代わりにファイルを読む（`mode = "memory"` の本体・JWKS・上流の鍵・Proxy-Wasm のデータ）。ワーカーは
  それをメモリで使うので、Landlock はその読み取りを見ない。VDS の場合、どのファイルを読むかは制御プレーンが決める（[B-657](../bugs/B-657-vds-snapshot-reads-files-outside-landlock.md)）。
- `docs/guide/security.md` のスレッドの表は、コンパイルのプール（rayon）を挙げていない。名前解決は offload のプールで行うという文は、
  データプレーンと gRPC の VDS にしか当たらない（REST の VDS・ACME・OpenTelemetry は自分で引く。ヘルスチェックは全体の ruleset の中で
  自分で引く）（[B-659](../bugs/B-659-security-guide-thread-table-and-name-resolution.md)）。
- 特権を落とす構成では、外のスレッドも降格先の利用者で動く（`setuid` は全スレッドに効く。B-508）。

### 案（決めた基準と、スレッドごとの答え）

基準（2026-12-13 の依頼）:

1. 狭めるのは、ネットワークの入力を解析し、かつファイルの要るものが起動時に分かる（または新しい ruleset で作り直せる）スレッドだけ。
2. 今動いているリロード・発行を失敗させない。
3. ruleset は seccomp の前に作り、各スレッドが `landlock_restrict_self` で自分に掛ける（B-514 の形）。
4. Landlock が無いカーネルでは今と同じ動き。

| スレッド | 答え | 理由 |
|---|---|---|
| ログ・シグナル・キャッシュの掃除・アクセスログの書き手・OpenTelemetry・コンパイルのプール | 外に残す | ネットワークの入力を解析しない（基準 1）。アクセスログの書き手はリロードでファイルが変わる。費用は小さいので、キャッシュの掃除とシグナルに「何も許さない」ruleset を掛ける案は別に検討できる（効果も小さい） |
| 設定のリロード | 外に残す | 読むパスがリロードのたびに変わり、起動時に作る ruleset では足りない。作り直すには seccomp に 444・445 を足す必要があり、許可を広げる。狭めると、今通るリロード（新しいディレクトリの File のルート・新しい鍵の置き場所）が失敗する（基準 2） |
| 証明書のリロード | 外に残す | ネットワークの入力を解析しない（基準 1。読むのはローカルの PEM）。ディレクトリ単位の規則でも、リンクの先を別のディレクトリへ付け替える運用（certbot の `live/` など）で今通るリロードが失敗し得る（基準 2） |
| VDS | **分けて狭める** | 制御プレーンの応答を解析する（基準 1 の前半）が、そのまま狭めるとリロードと同じ理由で失敗する。そこで、ネットワークの部分（接続・TLS・HTTP/1.1 または HTTP/2・JSON/protobuf の解析・オーバーレイの組み立て）だけを狭いスレッドに残し、オーバーレイの適用（`reload_config`）は設定のリロードのスレッド（外）へ渡す（`RELOAD_FLAG` と同じ印 + オーバーレイの受け渡し）。`token_file` と mTLS のファイルも、外のスレッドが読んでメモリで渡す（Secret の付け替え・置き場所の変更でも今と同じ）。こうすると狭いスレッドはファイルを何も開かない。REST の名前解決は gRPC と同じく offload のプールへ移す（プールは中で動く）。狭い ruleset は「FS を全部扱い、何も許さない」になる |
| ACME の発行 | **分けて狭める** | CA の応答を解析する（基準 1）。要るファイルは起動時に決まるが、ディレクトリを消されたときの作り直し（`create_missing_dirs`）やリンクの付け替えで、ディレクトリ単位の規則でも今通る発行が失敗し得る（基準 2）。VDS と同じく、プロトコル（JWS の署名・JSON・PEM・DER の解析）を狭いスレッドに置き、ファイルの読み書き（`account.key`・証明書の期限の確かめ・`write_atomic`・`placeholder` の unlink）は外の小さな手伝いのスレッド（または証明書のリロードのスレッド）に頼む。狭いスレッドはファイルを開かない。CA の名前解決は offload のプールへ移す |
| HTTP-01 の応答 | そのまま（既に中） | — |

作り方（VDS・ACME 共通）:

- `apply_security_restrictions` の中で、全体の ruleset を作った直後・seccomp の前に「FS を全部扱い、規則が 0 個」の ruleset を作り、fd を
  静的に持つ（全体の `LANDLOCK_RULESET_FD` とは別。`landlock_restrict_current_thread` と同じ形の、別のスレッドローカルの印）。
  ネットワークの部分のスレッドは、最初の接続の前（とループの頭）にそれを自分に掛ける。サンドボックスより前に動き出すスレッド
  （VDS は起動の待ちのために Landlock の前に動く）は、fd ができるまで何もしない（今の B-514 の形と同じ）。
- Landlock が無い・`enable_landlock = false` なら fd は無く、何もしない（基準 4）。
- 手伝いのスレッドとの受け渡しはチャネル（制御プレーンのスレッドだけ。データプレーンには何も載らない）。

失敗の形:

- ruleset を作れない（古いカーネル・ABI 0）: 全体の Landlock と同じく `allow_security_failures` に従う。狭い ruleset だけ作れないことは
  無い（同じ syscall）。
- 掛ける前に VDS が最初の接続をする（起動の待ちの間）: その接続は今と同じく外で動く。待ちの後の接続から狭まる。待ちの間も狭めるには、
  VDS のスレッドより前に ruleset を作る必要があり、Landlock の他の準備（パスの収集）と順番を入れ替える設計が要る（別に決める）。
- 手伝いのスレッドが止まる・詰まる: 発行・VDS の適用が進まない。今と同じログ（`[VDS] …`・`ACME …`）で分かるようにする。

要る試験:

- 子プロセスで（`src/security.rs` の `landlock_b230_tests`・`landlock_b514_tests` の形）、狭い ruleset を掛けたスレッドがどのファイルも開けず、
  手伝いのスレッドは開けること。Landlock の無いカーネルでは飛ばす（aofish の WSL2 6.6 は `CONFIG_SECURITY_LANDLOCK=y`・
  `CONFIG_LSM` の先頭に landlock なので、使えるはず。GitHub のランナーも使える）。
- 自己完結型 E2E: Landlock 付きで、REST・gRPC の VDS がスナップショットを適用できる（`token_file` を Kubernetes と同じ `..data` の付け替えで
  替えても）こと、VDS の名前で引く制御プレーンにつながること。
- ACME の Pebble の E2E（既存）を Landlock 付きで回し、発行・更新・ディレクトリを消した後の作り直しが今と同じく通ること。
- `/proc/<pid>/task/*/status` の `Seccomp`・Landlock の有無の確かめ（名前の無いスレッドがあるので、VDS・ACME のスレッドには名前を付けたまま
  にする）。

