# F-345: Landlock の外に残すスレッド（設定と証明書のリロード・ACME の発行）に、専用の狭い ruleset を掛ける

**状態: 実装済み（2026-12-06 起票。[B-514](../bugs/B-514-landlock-outside-threads-offload-pool.md) の改修案から。[B-508](../bugs/B-508-landlock-cert-dir-note-unverified.md) の確かめで、リロードのスレッドに全体の ruleset を掛ける案は採らないと決めた。2026-12-13 に下の「調査」を足し、同じ日に VDS と ACME の発行だけを狭めた。下の「実装」。2026-12-14 にレビューで直した。下の「見直し」。2026-12-20 の 4 回目のレビューで、試験の飛ばしと先の無いリンクを直した。下の「見直し（4 回目）」）**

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

## 実装（2026-12-13）

依頼の決定: 狭めるのは VDS と ACME の発行だけ。ネットワークと解析の部分を「FS の権利を全部扱い、何も許さない」ruleset の下で動かし、ファイルの
読み書きは Landlock の外の手伝いのスレッドへチャネルで頼む。REST の VDS と ACME の名前解決は offload のプールへ移す（見直しで、制御プレーンの
名前解決の専用スレッドへ移した）。ほかのスレッドは上の
表のとおり外に残す。ruleset は seccomp の前に作り（seccomp の許可に 444・445 を足さない）、各スレッドが `landlock_restrict_self` で自分に掛ける。
Landlock の無い構成では何も変わらない。データプレーンには何も足さない。

- ruleset: `apply_landlock`（`src/security.rs`）が全体の ruleset の直後に、同じ `handled_access_fs`（その ABI の FS の権利の全部）で規則が 0 個の
  ruleset を作り、`LANDLOCK_NO_FS_FD` に置く。`security::landlock_deny_files_current_thread(name)` がスレッドに 1 回だけ掛ける（no_new_privs を
  立ててから。fd が無い間は何もしない）。掛ける前に `offload::warmup` で offload のプールを作る（掛けたスレッドがプールを最初に作ると、プールの
  スレッドが ruleset を継いでワーカーのファイル操作と名前解決が全部失敗する）。掛けたら `info!` を 1 行出す（`Landlock: the <name> thread can no
  longer open, create, remove or rename files (a helper thread does its file work)`。最初の版は `now runs without file access` で、言い過ぎ
  だったので見直しで直した）。
- VDS（`src/vds.rs`・`src/vds_grpc.rs`）: `spawn_if_enabled` が通信のスレッド（`veil-vds`）と一緒に手伝い（`veil-vds-files`、`FileHelper`）を作る
  （どちらもサンドボックスの前）。頼めるのは「`token_file` を読み直す」と「オーバーレイを当てて設定を読み直す（差し替え → `reload_config`〈B-657 の
  確かめは読む所〉、失敗したら戻す）」の 2 つだけで、パス（`token_file`・設定のファイル）は手伝いが持つ（閉包を渡さないので、通信のスレッドは
  読むパスを選べない）。REST はループの頭で、gRPC はセッションのループの頭・受け取りの待ちの 0.5 秒ごと・メッセージを受けるたびに、
  `landlock_deny_files_current_thread("VDS")` を呼ぶ。mTLS の CA・証明書・鍵（`ca_cert`・`client_cert`・`client_key`）は手伝いへ
  移さず、今までどおり通信の前に 1 回だけ読む（REST は main が `spawn_if_enabled` の `HttpClient::new` で、gRPC はスレッドの始めの
  `vds_grpc::connector` で。どちらも制御プレーンの入力を読む前で、Landlock はまだ無い）。59064655 でも同じく 1 回だけで、
  セッション・再接続のたびには読み直さない（`vds_grpc::run_async` が `connector(&cfg)` をループの前で 1 回、REST は
  `spawn_if_enabled` で 1 回）。差し替えには前から再起動が要り、F-345 でローテーションの動きは変わらない（`vds.md` に
  「差し替えるには再起動」と書いた）。読み直すのは `token_file` だけで、これは手伝いが読む。
- ACME（`src/acme/mod.rs`・`src/entry.rs`）: 降格の後・サンドボックスの前に手伝い（`veil-acme-files`、`spawn_file_thread`）を作り、CA と話す発行の
  スレッド（`veil-acme`、`spawn`）はサンドボックスの後（HTTP-01 の応答と同じ所）で作る（全体の ruleset を継ぎ、さらに何も開けなくする）。頼みは
  「発行が要るか」「CA への TLS の設定（`directory_ca_cert`・システムの信頼ストアを読む）」「アカウントの鍵（無ければ作って書く）」「発行した鍵と
  証明書を書き、目印を消し、リロードを求める」の 4 つで、パスは手伝いが持つ。
- 名前解決（`src/ctrl_http.rs` の `resolve`）: IP の文字列はその場で、名前は最初の版では `offload::run_on_fs_pool` で引いた（プールは全体の
  Landlock の中）。見直しで制御プレーンの名前解決の専用スレッド（`veil-ctrl-dns`）へ移した（下の「見直し」）。この時点では、REST の VDS の
  サーバと ACME の `directory_url` をホスト名で書くと、名前解決のファイルが `landlock_read_paths` に要るようになった。3 回目の見直しで、
  名前解決のスレッドを全体の ruleset から外して専用の ruleset にしたので、要らなくなった（下の「見直し（3 回目）」）。
- 残ること（文書に書いた）: VDS の通信のスレッドは起動の待ち（`initial_fetch_timeout_ms`）のためにサンドボックスより前に動くので、それまでに
  送る要求と、そのとき進んでいる REST の長いポーリング・gRPC のストリームの最初の 0.5 秒は Landlock の外で動く。

### スレッドの表（実装の後）

| スレッド | Landlock |
|---|---|
| main・ワーカー・接続の集約・静的配信の監視・HTTP-01 の応答・offload のプール・ヘルスチェック・Proxy-Wasm の tick・gRPC・エポック | 中（前と同じ） |
| 制御プレーンの名前解決（`veil-ctrl-dns-1`〜`4`。見直しで足し、3 回目の見直しで 4 本にした） | 専用の ruleset（名前解決の読む場所の読み取りだけ。サンドボックスの前に作り、ruleset ができたら引く前に自分に掛ける） |
| VDS の通信（`veil-vds`） | ファイルを開く・作る・消す・名前を変えることができない（サンドボックスができた後。前は外）。権限・時刻の変更・`stat`・持っている記述子は対象外（F-369） |
| ACME の発行（`veil-acme`） | 全体の ruleset を継ぎ、さらにファイルを開く・作る・消す・名前を変えることができない（サンドボックスの後に作る。前は外）。同上 |
| VDS のファイルの手伝い（`veil-vds-files`）・ACME のファイルの手伝い（`veil-acme-files`） | 外（新しい。決まった頼みだけを受ける） |
| ログ・シグナル・設定のリロード・証明書のリロード・キャッシュの掃除・アクセスログの書き手・OpenTelemetry・Proxy-Wasm のコンパイルのプール | 外（前と同じ） |

### 試験

- 単体（子プロセス）`security::landlock_f345_tests::threads_without_file_access_leave_files_to_a_helper`: サンドボックスの前に作ったスレッド
  （VDS の形）と後に作ったスレッド（ACME の形）が、掛けた後は許可の下の読み取り・外の読み取り・ディレクトリの一覧・書き込みの許可の下の
  作成のどれも EACCES になり、手伝いのスレッドは外を読め、TCP は使え、offload のプールは全体の ruleset のまま（許可の下は読め、外は読めない）、
  掛けていないスレッドは読み書きできる。
- 自己完結型 E2E（`tests/standalone/privilege_tests.rs`）:
  - `f345_vds_rest_runs_without_file_access_under_landlock`・`f345_vds_grpc_runs_without_file_access_under_landlock`: Landlock だけを掛け、
    参照の制御プレーン（Rust）からスナップショットを適用し（REST は `localhost` で引く）、Kubernetes の Secret と同じ `..data` の付け替えで
    トークンを替え、新しいトークンだけを受ける制御プレーンの新しいスナップショットを適用する。`veil-vds` の no_new_privs が 1、
    `veil-vds-files` が 0、ワーカーが 1。
  - `f345_vds_grpc_with_seccomp_and_landlock`: seccomp も掛け、`veil-vds`・`veil-vds-files` を含む全部のスレッドの `Seccomp` が 2。
  - `b508_vds_token_file_is_reread_outside_landlock`（名前を変えた。前は `veil-vds` が外〈no_new_privs 0〉であることを確かめていた）と
    `b514_acme_http01_responder_starts_inside_the_sandbox`（前は `veil-acme` が 0。今は `veil-acme` が 1・`veil-acme-files` が 0 で、
    手伝いがアカウントの鍵を書くこと）。
  - ACME の Pebble の E2E（`tests/acme/pebble_e2e.sh`）は既定で Landlock を掛ける（`VEIL_ACME_E2E_LANDLOCK=0` で外す）。許可は配信の
    ディレクトリ・`/usr`・`/lib`・`/lib64` だけで（3 回目の見直しで名前解決のファイルを外した。`directory_url` は `localhost`）、証明書・鍵・
    置き場所・Pebble の CA は入れない。Docker が要るので、
    nightly の privileged の job（`container-security-nightly.yml` の `privileged-e2e`。root で `drop_privileges_user = "nobody"`）が回す。
- 結果（2026-12-14、WSL2 の Linux 6.6。Landlock が効く）:
  - 上の自己完結型 E2E の 5 本は、io_uring（`--features full`）と epoll（`--features full,epoll`）の両方で通った。`f345_` の 3 本は
    続けて 20 回ずつ回し、どちらも 20/20（飛ばした回は 0）。
  - 直す前に落ちること: `src` だけを 59064655 に戻して同じ試験を回すと、5 本とも落ちる。`f345_` の 3 本は
    `Landlock: the VDS thread now runs without file access`（そのときの文）が出ない（`veil-vds` の no_new_privs は 0 のまま）。`b508_` は `veil-vds-files`
    が無い。`b514_` は `veil-acme-files` が無く、`veil-acme` が 0。
  - 単体の子プロセスの試験は、最初の回に試験そのものの競合で落ちた（早く作ったスレッドがサンドボックスの前の呼び出しをするより先に、
    main が ruleset を作り終えると、その呼び出しで ruleset が掛かってしまう）。スレッドの用意ができてから main が ruleset を作るように直し、
    `--features full` の関係する単体（`security`・`config`・`vds` など 311 本）と `--no-default-features --features vds` の単体の全部
    （985 本）の中で通った。子プロセスの 2 本（F-345 と B-514 の offload のプール）は、同じバイナリで続けて 20 回回して 20/20。

## 見直し（2026-12-14）

統合の前のレビュー（2 回目）の指摘を直した。

- 制御プレーンの名前解決（`src/ctrl_http.rs`）: 最初の版は REST の VDS・ACME の名前を offload のプールで引いたので、ワーカーのファイル操作
  （静的配信の `open` など）の列に並び、詰まった名前解決（応答しない DNS）が VDS・ACME と終了を止め得た。専用のスレッド（`veil-ctrl-dns`）を
  1 本作り、そこで引く。スレッドはサンドボックスの前に作る（`ctrl_http::start_resolver`。`vds::spawn_if_enabled`・`acme::spawn_file_thread`、
  念のため `landlock_deny_files_current_thread` の中でも）ので、何も許さない ruleset を継がず、ruleset ができたらジョブの前に全体の ruleset を
  自分に掛ける（プールのスレッドと同じ）。呼び手は答えを接続のタイムアウト（REST の VDS・ACME は 5 秒、gRPC の VDS は 10 秒）の内だけ待ち、
  過ぎたらその回の接続の失敗にする（期限を過ぎた頼みは、スレッドが引かずに捨てる）。gRPC の VDS も同じ関数を使う（小さい変更で済んだ。
  VDS のランタイムは VDS のストリームしか動かさないので、上限付きの待ちで止まるのは VDS だけ）。これで `offload::run_on_fs_pool` は試験の
  専用に戻した。
- 名前解決のファイルの警告（`src/config/sandbox_paths.rs` の `landlock_name_resolution_warning`。`landlock_config_warnings_in` から。
  3 回目の見直しで取り除いた）:
  Landlock が有効で、ACME（`directory_url` のホスト名）かホスト名で書いた VDS のサーバ（`server`・`servers`）を使い、`landlock_read_paths`
  （と `landlock_write_paths`）が `/etc/resolv.conf` か `/etc/hosts` を覆わないとき、起動時と `veil -t` が F-344 の形で警告する（足すもの
  〈`/etc/resolv.conf`・`/etc/hosts`・`/etc/nsswitch.conf`〉を文に書く）。`examples/config.toml` の Landlock の注記・`landlock_read_paths`・
  `sandbox_ro_bind_mounts` の名前解決の説明・ACME の要件を合わせて直し、F-339 の表の行を「アップグレード後に絞った `landlock_read_paths` が
  名前解決のファイルを覆わないと、ACME とホスト名の VDS の名前解決が失敗する。起動時と `veil -t` が警告する」にした。
- 言い過ぎの訂正: 何も許さない ruleset が止めるのは、ファイルを開く（読む・書く・実行・ディレクトリの一覧）・作る・消す・名前を変える・
  切り詰めることで、ファイルの権限・時刻・拡張属性の変更（`chmod`・`fchmod`・`fchmodat`・`utimensat`・`setxattr`）、`stat`、スレッドが既に
  持っている記述子は Landlock の対象外。文書（`security.md`・`acme.md`・`vds.md` と日本語版）・ログの行・コメントを「開く・作る・消す・
  名前を変えることができない」に直した。この 2 本のスレッドで権限と時刻の変更も拒む案は [F-369](F-369-seccomp-per-thread-metadata-deny.md)
  に分けた（実装しない）。
- ACME の手伝い（`veil-acme-files`）の終わり方: 最初の版は、停止の印が立つと受け取りのタイムアウト（0.5 秒）ごとに抜けたので、発行の途中で
  `veil::shutdown()` が来ると、発行した証明書を書く前に手伝いが終わり、証明書を捨てていた。窓口（`Sender`）がまだ置き場所にある間
  （発行のスレッドが無い）だけ、タイムアウトで抜ける。持ち去った後は、発行のスレッドが終わって窓口を落とす（`Disconnected`）まで頼みを受ける。
- 単体の子プロセスの試験（`src/security.rs` の B-230・B-514・F-345）: 共通の `landlock_child::run` で子を起動し、120 秒で終わらなければ止めて
  失敗にする（前は `Command::output()` で待ち続けた）。F-345 の子は、結果の送り手をスレッドへ移すだけにし（main が送り手を持っていて、
  スレッドが panic すると受け取りが終わらなかった）、受け取りを 60 秒で区切る。
- `b514_acme_http01_responder_starts_inside_the_sandbox`: ACME の置き場所を全体の Landlock の許可の外（別の一時ディレクトリ）に置いた。
  アカウントの鍵を書けるのは Landlock の外の手伝いだけになる（前は許可の下で、発行のスレッドが書いても通った）。`veil-acme` の
  no_new_privs の 1 は全体の Landlock を継いだことしか示さないとコメントに書いた。
- 飛ばさずに失敗させる構え（`VEIL_E2E_REQUIRE_LANDLOCK=1`）: Landlock の自己完結型 E2E（`f345_`・`b508_`・`b514_`、B-657 の `b657_`）は、
  Landlock が無い・一時ディレクトリが既定の許可の下にあるときに飛ばしていた。`VEIL_E2E_REQUIRE_ROOT` と同じく、この変数が `1` なら失敗に
  する（`privilege_tests.rs` の `landlock_cannot_run`）。単体の子プロセスの試験も同じ（`landlock_child::unavailable` が終了コード 1）。
  GitHub の nightly の `standalone-e2e`・`privileged-e2e` と、`ci.yml` の単体の job で設定した（ランナーは Landlock が使える）。この構えは
  B-657 の試験にも効くが、F-345 の試験が大半なので F-345 の側に入れた。
- rustdoc（`RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --no-default-features --features full,api`）: 公開の項目から `pub(crate)` の
  項目へのリンク（`HttpClient::with_tls_config`・`FileHelper`）で落ちていた。リンクでなくコードの書体にした。
  part 2 で足したほかのリンクも見直し、`pub(crate)` から private の `resolver` へのリンクもコードの書体にした。
- 結果（2026-12-14、aofish の WSL2 の Linux 6.6。Landlock が効く。B-657 の見直しと合わせた木）: `cargo fmt --check`、clippy
  `--all-targets -D warnings`（`full`・`--no-default-features`・`vds` だけ・`acme` だけ）、上の rustdoc が通った。単体は
  `VEIL_E2E_REQUIRE_LANDLOCK=1` で、`--features full` の関係する 337 本・`--no-default-features --features vds` の 987 本・`acme` の 770 本が
  通り、子プロセスの 3 本（B-230・B-514・F-345）は飛ばさずに走った。自己完結型 E2E も `VEIL_E2E_REQUIRE_LANDLOCK=1` で、変えた試験
  （`f345_` の 3 本・`b508_vds`・`b514_acme`・`b657_vds`）が io_uring と epoll の両方で通り、`f345_`・`b657_`・`b514_acme` を続けて 20 回ずつ
  回して両方とも 20/20（Landlock を飛ばした回は 0）。F-345 だけの木でも fmt・clippy（`full`・`--no-default-features`）・rustdoc が通った。

## 見直し（3 回目、2026-12-14）

統合の後のレビュー（3 回目）の指摘を直した。

- 名前解決のスレッドを全体の ruleset から外した。2 回目の版は、制御プレーンの名前解決のスレッドに全体の ruleset を掛け、
  `landlock_read_paths` が名前解決のファイルを覆わないと警告した。Landlock は辿った先の inode で判定するので、systemd-resolved の
  ホスト（`/etc/resolv.conf` → `../run/systemd/resolve/stub-resolv.conf`）では既定の一覧（`/etc`）でも読めず、libc が `127.0.0.1` へ
  問い合わせて制御プレーンの名前解決が全部失敗した。警告はリンクの名前の祖先（`/etc`）を見て黙っていた。ファイルそのものを挙げても、
  名前の付け替えで置き換わると読めない。
  - 各スレッドは、サンドボックスが ruleset を作った後の最初の名前解決の前に、専用の ruleset を 1 回だけ自分に掛ける
    （`security::landlock_confine_resolver_thread`）。許すのは読み取り（`READ_FILE`・`READ_DIR`）だけで、`/etc`・`/usr`・`/lib`・`/lib64`、
    名前解決のファイル（`/etc/resolv.conf`・`/etc/hosts`・`/etc/nsswitch.conf`・`/etc/gai.conf`・`/etc/host.conf`・`/etc/services`）のうち
    実体がその外にあるものの実体を置くディレクトリ、`landlock_read_paths` の項目。扱うアクセスはその ABI が知る FS の権利の全部
    （`landlock_fs_rights`。全体の ruleset と同じ）。ネットワークの権利（ABI 4 の TCP の bind・connect）と scope（ABI 6）は扱わない
    （名前解決は DNS へ繋ぐ。全体の ruleset も扱わない）。ruleset は `apply_landlock` が seccomp の前に作る（`resolver_read_paths` が
    リンクを 1 回解決し、`create_read_only_ruleset` が開けないパスを飛ばす）。Landlock が無効・使えないときは何も掛けない。掛けられ
    なかったスレッドは名前を引かずに誤りを返す（全体の外で DNS の応答を解析しない）。
  - スレッドは 4 本（`veil-ctrl-dns-1`〜`4`）にし、1 つの列を空いたスレッドが取る。1 本だと、止まった名前解決（約 10 秒）の後ろの頼みが
    期限を過ぎ、REST の VDS が健全な 2 台目のサーバへ移れず、止まった VDS の名前解決の後ろの ACME の名前解決も失敗した。作るのは今まで
    どおりサンドボックスの前（VDS・ACME・ファイルを開けなくする入口のどれか最初）でプロセスに 1 回。
  - 答えを待つ上限は、接続の上限と分けて `ctrl_http::LOOKUP_TIMEOUT`（30 秒。REST・gRPC の VDS と ACME で同じ）にした。前は接続の上限
    （5 秒）と同じで、glibc の再送の間隔（5 秒）と重なり、1 回の再送が要る名前解決が必ず失敗した。接続の上限は変えない。
  - `landlock_name_resolution_warning` とその呼び出し・試験を取り除き、「ACME・VDS には名前解決のファイルを `landlock_read_paths` に
    残す」という文（`acme.md`・`vds.md`・`security.md` と日本語版、`examples/config.toml`）を、専用の ruleset の説明（`security.md` の
    「Name resolution under Landlock」を新設）に置き換えた。F-339 の「アップグレードの後に名前解決が失敗する」という動きの変更の文も
    取り除いた。
  - 上流とヘルスチェックの名前解決（全体の ruleset の中。前からある）は [B-688](../bugs/B-688-upstream-name-resolution-files-outside-landlock-paths.md)
    に分けた（データプレーンなので、ここでは変えない）。
- Landlock の自己完結型 E2E の残りの飛ばし（`b522_symlink_switch_is_followed_on_reload_under_seccomp_and_landlock`・`run_watch_landlock`・
  `b508_landlock_reload`）も、一時ディレクトリが許可の下にあるときに `VEIL_E2E_REQUIRE_LANDLOCK=1` で失敗させる（`privilege_tests.rs` の
  `temp_dir_outside_the_allowed_paths` を Linux の全部の試験から使えるようにした）。
- 試験:
  - 単体 `ctrl_http::tests`: `a_stuck_lookup_does_not_hold_up_the_next_one`（止まる名前解決を差し込み、止まっている間に 2 つ目の頼みに
    別のスレッドが答える）、`a_lookup_whose_caller_gave_up_is_skipped`、`a_thread_that_cannot_be_confined_does_not_look_up`。
  - 単体 `security::landlock_resolver_tests`: `resolver_paths_add_the_directory_of_a_link_target_outside_the_base`（一時ディレクトリの
    リンクは先のディレクトリが入り、base の下の通常のファイル・無いファイル・先の無いリンクは何も足さない）、子プロセスの
    `resolver_threads_read_only_the_name_resolution_files`（掛けたスレッドは、掛けた後に名前の付け替えで置き換えたリンクの先のファイルを
    読め、外は読めず、作れず・書けず・消せない。サンドボックスの前に作ったスレッドは、全体の ruleset でなく専用の ruleset を掛け、
    `landlock_read_paths` に無い `/etc/hosts` を読める〈全体の ruleset の main は読めない〉）。
  - 自己完結型 E2E: `f345_control_plane_host_names_resolve_without_resolver_files_listed`（Landlock を掛け、`landlock_read_paths` を
    名前解決のファイルを含まない一覧に絞って、REST の VDS のサーバと ACME の `directory_url` を `localhost` で書く。スナップショットが
    当たり、ACME の発行のスレッドが `localhost` の待ち受けへ繋ぐ）。Pebble の E2E も名前解決のファイルを許可から外した（`directory_url` は
    `localhost`。Docker が要るので nightly の `privileged-e2e` で回る）。
- 試験の直し（最初の検証で分かった）: `resolver_threads_read_only_the_name_resolution_files` の 2 つ目の部分は、子のスレッドを作ってすぐ
  main が `apply_landlock` を呼んだので、スレッドの「サンドボックスの前」の確認（何もしない・外を読める）が ruleset ができた後に走る回が
  あった（21 回中 4〜5 回落ちた）。スレッドが確かめ終えたのを main が待ってからサンドボックスを掛ける。
- 結果（2026-12-14、aofish の WSL2 の Linux 6.6。Landlock が効く。B-657 の 3 回目と合わせた木）: `cargo fmt --check`、clippy
  `--all-targets -D warnings`（`full`・`full,epoll`・`--no-default-features`。最後の直しの後に `full`・`--no-default-features`・`full,api` を
  もう一度）、rustdoc（`--no-default-features --features full,api`）が通った。単体は `VEIL_E2E_REQUIRE_LANDLOCK=1` で、関係するモジュールの
  io_uring 184 本・epoll 185 本が通り、新しい試験（`ctrl_http::tests` の 5 本・`security::landlock_resolver_tests` の 3 本と B-657 の 5 本）を
  io_uring・epoll・`full,api` で 20 回ずつ回して 20/20。自己完結型 E2E も `VEIL_E2E_REQUIRE_LANDLOCK=1` で全部（3 つに分けた）が io_uring と
  epoll の両方で通り、変えた試験（`f345_`・`b657_`・`b508_`・`b522_`・`static_root_reload_tests::` の 20 本）を 20 回ずつ回して両方とも
  20/20。特権の E2E（root・新しい netns・`VEIL_E2E_REQUIRE_ROOT=1`・`--test-threads=1`。nightly の形）も両方で 5/5。F-345 だけの木でも
  fmt・clippy（`full`・`full,epoll`・`--no-default-features`）・rustdoc、単体（`ctrl_http::`・`security::`・`vds::`・`acme::`・
  `config::sandbox_paths::`。io_uring 82 本・epoll 83 本）、自己完結型 E2E（`f345_`・`b508_`・`b522_`・`b514_`・`static_root_reload_tests::` の
  20 本、両方）が通った。
  戻した証拠: `RESOLVER_THREADS` を 1 にすると `a_stuck_lookup_does_not_hold_up_the_next_one` が「a second lookup waited behind the
  stuck one」で落ちる。Pebble の E2E は Docker が要るので回していない（nightly の `privileged-e2e`）。

## 見直し（4 回目、2026-12-20）

- Landlock の自己完結型 E2E の飛ばし: `static_root_reload_tests.rs` の `tmp_under_allowed_paths()`（`run_added_by_reload`・
  `run_nested_root_removed`・`run_link_above_last_component` の seccomp と Landlock の版が使う）は、一時ディレクトリが既定の許可の下なら
  `skipped` を出して返すだけで、`VEIL_E2E_REQUIRE_LANDLOCK=1` でも失敗しなかった。Linux では `privilege_tests::temp_dir_outside_the_allowed_paths`
  （同じ変数で失敗）を通す。ほかの Unix は Landlock が無いので、今までどおり理由を出して飛ばすだけ。
- ほかの Landlock の飛ばしを調べた（`tests/standalone/` を `enable_landlock = true`・`landlock` で引き、試験ごとに飛ばし方を見た）:
  Landlock を掛ける自己完結型 E2E は全部、`landlock_started`（`landlock_started_within`）か `temp_dir_outside_the_allowed_paths` を通り、
  どちらも `landlock_cannot_run` で変数を見る（`privilege_tests.rs` の `b514_`・`b508_`・`f345_`・`b657_`・`privileged_b657_`、
  `static_root_reload_tests.rs` の `Fixture::start` → `sandbox_started`〈`b522_`・`b546_`・`b582_`・`b583_`〉・
  `b522_symlink_switch_is_followed_on_reload_under_seccomp_and_landlock`・`run_watch_landlock`、`protocol_parity_tests.rs` の
  `start_b508`）。子プロセスの単体（`src/security.rs` など）は `landlock_child::unavailable` で同じ変数を見る。残る `skipped:` は Landlock と
  関係ない: root の前提（`privileged_ready`。`VEIL_E2E_REQUIRE_ROOT` を見る）、root では起こらないことの試験（`b512_` の `unshare`・
  `running_as_root` のディレクトリの権限）、kTLS の ULP の無い核（`route_preview_tests.rs`・`standalone_e2e.rs`）。
- 名前解決のファイルの先の無いリンク: `security::resolver_read_paths` は、ruleset を作るときに実体が分からないファイル（先の無いリンク）を
  黙って飛ばしていたので、先が起動の後にできる構成（systemd-resolved が後から `stub-resolv.conf` を作るなど）では、後で先ができても
  制御プレーンの名前解決のスレッドから読めなかった。今はリンクの鎖を字面で辿り（`security::dangling_link_target_dir`。相対の先はその
  リンクのあるディレクトリから、40 回まで〈Linux の `MAXSYMLINKS` と同じ〉）、最後の先を置くディレクトリ（実体。途中のディレクトリの
  リンクと `..` は `canonicalize` が核と同じ順に解決する）が在って `/` でなければ、そのディレクトリを許す（base の下ならもう許されて
  いるので足さない）。何も許せないとき（ディレクトリが無い・`/`・輪）は、起動のときに 1 つ警告する（`Landlock: <ファイル> links to
  <最後の先>, which does not exist, and veil cannot allow its directory (it is missing or is /); the control-plane name resolution will not
  read it`。`resolver_read_paths` が文を返し、`apply_landlock` がログに出す）。リンクでない無いファイルは今までどおり黙って飛ばす（無くて
  よいファイルがある）。
- `/` の直下の実体: 実体が `/` の直下のファイルなら、`/` 全体でなくそのファイルだけを許す（前から）ので、名前の付け替えで置き換わると
  読めない。`security.md`（英日）はディレクトリを許すとだけ書いていたので、この例外と先の無いリンクの扱いを書き足した
  （`docs/dev/security-and-ops.md` も）。
- 試験:
  - 単体 `security::landlock_resolver_tests::resolver_paths_follow_dangling_link_chains`: 相対の鎖・`..`・ディレクトリのリンクを通る先の
    無いリンクは、最後の先のディレクトリを許す。ディレクトリが無い・`/` の直下・輪は何も許さず、ファイルと最後の先を示す警告を 1 つ返す。
    リンクでない無いファイルは黙って飛ばす。`/` の場合は、root でないと `/` の直下にファイルを作れないので、単体で確かめる（許さず警告）。
  - 単体 `resolver_paths_add_the_directory_of_a_link_target_outside_the_base`: 先の無いリンクは先を置くディレクトリが入り、先が base の
    下なら何も足さない、に直した。
  - 子プロセスの `resolver_threads_read_only_the_name_resolution_files` に部分を足した: 先の無いリンクの鎖から作った ruleset を掛けた
    スレッドは、掛けた後に main が作った先をリンクから読め、外は読めない。
- 結果（2026-12-20、aofish の WSL2 の Linux 6.6。Landlock が効く。B-657 の 4 回目と合わせた木）: fmt・clippy・rustdoc・単体・自己完結型
  E2E・特権の E2E は B-657 の「結果（4 回目）」のとおり（`security::landlock_resolver_tests::` の 4 本を io_uring・epoll・`full,api` で
  20 回ずつ 20/20、`static_root_reload_tests::` を含む自己完結型 E2E は飛ばし無しで両方とも通り、`b582_`・`b583_` の seccomp と Landlock の
  版を 20 回ずつ 20/20）。aofish の一時ディレクトリは許可の外なので、飛ばしの道そのものは通らない（変数で失敗させる直しは、一時
  ディレクトリが許可の下にある環境のため）。F-345 だけの差分を 5f1e379b に当てた木でも clippy（`full`・`--no-default-features`）が
  通った。
  戻した証拠: 4 回目の木から、先の無いリンクの先のディレクトリを許す所だけを外す（3 回目と同じく黙って飛ばす）と、
  `security::landlock_resolver_tests` の 4 本のうち 3 本が落ちた（`resolver_paths_follow_dangling_link_chains` と
  `resolver_paths_add_the_directory_of_a_link_target_outside_the_base` は先のディレクトリが入らず、子プロセスの
  `resolver_threads_read_only_the_name_resolution_files` は ruleset を掛けた後にできた先をリンクから読めない）。

### 4 回目の差分の見直しで直した 2 件（2026-12-20）

- 先の無いリンクの警告は、VDS も ACME も使わない起動でも出ていた（`full` のビルドは、どちらの設定が無くても名前解決の
  ruleset を組む）。制御プレーンの名前解決のスレッドを作っている起動（`ctrl_http::resolver_started`）でだけ警告にし、
  そうでなければ debug にした。
- リンクの輪・40 個を超える鎖は、「先が無い・ディレクトリが無いか `/`」という違う理由の文になっていた。別の答え
  （`DanglingLink::TooManyLinks`）と文（`is a loop or a chain of too many symbolic links`）にし、試験
  `resolver_paths_follow_dangling_link_chains` が文を確かめるようにした。ガイド（英日）も合わせた。
