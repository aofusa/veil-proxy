# B-514: 要求の仕事をする offload のプールと、インターネットからの要求を受ける ACME の HTTP-01 のスレッドが、Landlock の外で動くことがある

**状態: 修正済み（2026-12-01、fix/v0120-startup-config。2026-11-30 起票。[B-508](B-508-landlock-cert-dir-note-unverified.md) の確かめ
〈2026-11-29〉で見つけ、批評とコードで確かめた）**

## 事象

- Landlock は `landlock_restrict_self` を呼んだスレッド（`src/security.rs:1699` の main。`src/entry.rs:871`）と、その後に作るスレッドにしか掛から
  ない。先に作ったスレッドは、自分で `landlock_restrict_current_thread`（`src/security.rs:1724-1748`）を呼ばない限り外にいる（呼ぶのは
  ヘルスチェック・Wasm の tick・Wasm の gRPC だけ。`src/server.rs:721`・`:549`・`:678`）。設定・証明書のリロード、VDS、ACME の発行のスレッドを
  外に置くのは [B-219](B-219-seccomp-landlock-worker-threads-only.md) で決めたこと（ファイルを読み書きするため。seccomp は TSYNC で全スレッドに
  掛かる）。
- offload のプール（`veil-fs-offload`）は、最初に `offload()` を呼んだドライバのあるスレッドが、Lazy の初期化で作る（`src/runtime/offload.rs:86-87`・
  `:339-364`。ドライバの無いスレッドはその場で実行する）。Linux では前もって作らない（`offload::warmup()` を呼ぶのは FreeBSD の capsicum の分岐の
  `src/entry.rs:1178` だけ）。作られたスレッドは、作ったスレッドの Landlock を継ぐ。
  - ドライバのある背景のスレッドは、gRPC の VDS（`veil-vds`。`src/vds.rs:367-372` で Landlock より前に作り、`src/vds_grpc.rs:163` で
    `runtime::block_on`）だけ。接続先をホスト名で書くと、`TcpStream::connect_str`（`src/vds_grpc.rs:277`）→ `runtime::dns` の名前の解決
    （`src/runtime/dns.rs:44-58`。IP のリテラル以外は offload）で、`veil-vds` が最初に offload を呼ぶ。`initial_fetch_timeout_ms` > 0 なら main が
    最初のスナップショットを待つ（`src/vds.rs:376`・`:419-434`）ので、最初のスナップショットが期限内に届けば、プールは必ずサンドボックスより前に
    Landlock の外にできる（届かなくても、`veil-vds` が TLS の準備〈`src/vds_grpc.rs:183-190`〉で止まらなければ、接続の前の名前の解決でまず作る
    見込み。推測）。既定の 0 でも、
    `veil-vds` がワーカーより先に offload する見込みが高い（競争なので推測）。
  - その結果、ワーカーが offload する静的配信・キャッシュのファイル操作（例: 静的配信の `src/cache/static_file.rs:203`〈ワーカーの上の `RESOLVE_CACHED` で
    開けないとき。`src/cache/resolve.rs:993-997`〉、ディスクのキャッシュの `src/proxy/cache_lookup.rs:435`。ディスクバッファの
    `src/proxy/buffered.rs:657` も同じ）が
    Landlock を通らない。静的配信の封じ込めは `openat2` の `RESOLVE_BENEATH`（[F-153](../features/F-153-static-open-resolve-beneath.md)）でも
    掛かるので、失うのは多層の守りのうちの Landlock の層。
  - REST の VDS は `ctrl_http` のブロッキングで、ドライバが無く offload しないので起きない。
- ACME の HTTP-01 の応答のスレッド（`veil-acme-http01` と、接続ごとの `veil-acme-conn`。`src/acme/challenge.rs:81-126`）は、インターネットからの
  要求を受けて解析するのに、Landlock の外にいる（`acme::bootstrap` で、降格・Landlock の前に作る。`src/entry.rs:208`）。ファイルを使わないので、
  ヘルスチェックと同じく自分に掛けられる。
- `docs/guide/security.md:112-119`・ja `:112-117` の「どのスレッドに掛かるか」は、Landlock の外のスレッドとして設定・証明書のリロード・VDS・ACME だけを
  挙げ、ログ（ftlog）・OpenTelemetry・アクセスログの書き出し・シグナル・キャッシュの掃除（`src/server.rs:471-516` は呼ばない）・ACME の HTTP-01・
  offload のプール（上の条件のとき）を書いていない。

## 確かめたこと

- コードを読んで流れを追った（上の行）。作ったスレッドの Landlock を子のスレッドが継ぐこと（掛ける前に作ったスレッドが、掛けた後に作った子も
  許可の外を読めること）は、B-508 の実験（Linux 6.8・ABI 4）で確かめた。
- veil を gRPC の VDS（ホスト名の接続先）と Landlock で動かして、プールのスレッドが許可の外を開けることは確かめていない。

## 改修案

- offload のプールのスレッドが、仕事の前に一度だけ `landlock_restrict_current_thread()` を呼ぶ（ruleset ができるまでは何もしない今の形を使う。
  スレッドローカルの印で 2 度目を省く）。または main が Landlock を掛けた直後にプールを作る（`offload::warmup()` を Linux でも呼ぶ）。後者だけでは、
  先に `veil-vds` が作った場合に効かないので、前者を入れる。
- ACME の HTTP-01 のスレッドも、受理の周回の始めに `landlock_restrict_current_thread()` を呼ぶ（接続のスレッドはそれを継ぐ）。
- リロード（と ACME の発行）のスレッドに専用の狭い ruleset（証明書・鍵・`client_ca` のディレクトリの読み取り、ACME は証明書のディレクトリと
  `storage_dir` の書き込みも）を掛けるかを決める（ruleset は seccomp の前に main で作る。`landlock_create_ruleset`・`landlock_add_rule` は seccomp の
  許可に無い。Kubernetes の `..data` の付け替えのため、ディレクトリ単位にする）。設定のリロード・VDS のスレッドは設定しだいでどこでも読むので、
  同じ方法では封じにくい。
- `security.md`（英日）の「どのスレッドに掛かるか」に、外のスレッドを全部書く。
- 試験: Landlock の掛かり方を確かめる試験は `tests/` に無い（B-219 の試験は seccomp だけ）。自己完結型 E2E で、gRPC の VDS（試験の参照サーバ）を
  ホスト名で指し、Landlock を有効にして、許可の外のファイルを静的配信のルートで開けないこと（offload の経路を通す設定で）を確かめる。

## 対応（2026-12-01）

- offload の FS のプール（`veil-fs-offload`）: プールの各スレッドが、ジョブの前に `security::landlock_restrict_current_thread()` を呼ぶ
  （`OffloadPool::spawn` の `sandboxed`）。ruleset ができるまでは何もせず、掛けた後はスレッドローカルの印を見るだけ。誰がプールを
  作っても（Landlock の外の `veil-vds` が先に作っても）、サンドボックスの後のジョブは Landlock の中で実行される。Landlock の中の
  スレッドが作ったプールでは同じ ruleset が 2 層になるが、許可は変わらない。ハンドラのプール（`veil-handler`。アプリケーションの
  コード）は対象にしない。
  - 名前解決（上流のホスト名・ホスト名で書いた VDS のサーバ）は、このプールで行うので Landlock の中になる。既定の
    `landlock_read_paths` は `/etc` を含むので通る。パスを絞っていて VDS だけがホスト名を使う構成は、`/etc/resolv.conf`・
    `/etc/hosts`・`/etc/nsswitch.conf` を足す必要がある（今までは、プールが Landlock の外にできていれば通っていた。挙動の変更として
    リリースノートに書く）。
- ACME の HTTP-01 の応答: 待ち受けの bind（起動の準備。1024 未満のポートのため降格の前）と、応答の開始（`acme::serve_challenges`）を
  分けた。応答のスレッド（`veil-acme-http01`・接続ごとの `veil-acme-conn`）は、サンドボックスを掛けた後に起動のスレッドが作るので、
  Landlock を継ぐ。それまでに届いた接続はカーネルの待ち行列で待つ（発行のスレッドは降格の後・サンドボックスの前に起こすが、検証の
  要求が先に届いても、数ミリ秒後に応答が始まる）。
- Proxy-Wasm のエポックのスレッド（`veil-wasm-epoch`。設定の読み込み・リロードで作られる）: エポックを進めるたびに
  `landlock_restrict_current_thread()` を呼ぶ。
- 専用の狭い ruleset をリロード・ACME の発行のスレッドに掛ける案は、ここでは入れていない（別のチケットにする）。
- 文書: `docs/guide/security.md`（英日）の「サンドボックスが掛かるスレッド」を表にし、中のスレッド・外のスレッド（ログ・シグナル・
  設定と証明書のリロード・VDS・ACME の発行・キャッシュの掃除・アクセスログの書き出し・OpenTelemetry の送信）を全部書いた。名前解決に
  要るファイルも書いた。`examples/config.toml` の注記、`AGENTS.md` の規則。
- 試験:
  - 単体（子プロセス）: `security::landlock_b514_tests::fs_offload_pool_created_before_the_sandbox_is_restricted`（プールを先に作り、
    その後で Landlock を掛ける。プールのジョブ 64 個が、許可の外のファイルを EACCES で読めず、許可の中は読める）。
    2026-12-05 の否定の確認: プールの側のフラグを切ると、試験は `FAILED: job 63 read a file outside the allowed paths: Ok(())` のような行を出して失敗する。
  - 単体: `acme::challenge::tests::bound_listener_answers_only_after_serve`（bind しただけでは応答せず、serve の後に応答する）。
  - 自己完結型 E2E（seccomp を切って Landlock だけを有効にした構成。この構成では、Landlock を掛けたスレッドと、その後に作られた
    スレッドだけが no_new_privs を持つので、`/proc/<pid>/task/*/status` でスレッドごとに見分けられる）:
    `privilege_tests::b514_acme_http01_responder_starts_inside_the_sandbox`（`veil-acme-http01` は no_new_privs が 1、発行の
    `veil-acme` は 0）、`b514_wasm_epoch_thread_restricts_itself`（`veil-wasm-epoch` が 1 になる）。
  - gRPC の VDS をホスト名で指す構成の E2E（プールが実際に Landlock の外にできる経路）は入れていない（単体の試験が同じ状態を作る）。

## 関連

- [B-219](B-219-seccomp-landlock-worker-threads-only.md)（seccomp・Landlock を背景のスレッドにも掛けた）
- [B-508](B-508-landlock-cert-dir-note-unverified.md)（リロードのスレッドが Landlock の外なので、証明書のディレクトリを許可に入れなくてよい）
- [B-512](B-512-sandbox-namespaces-after-threads.md)（名前空間も先に作ったスレッドに効かない）
- [F-153](../features/F-153-static-open-resolve-beneath.md)（静的配信の封じ込め）
