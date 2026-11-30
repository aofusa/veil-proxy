# B-508: `tls.md` 等の「Landlock を有効にするなら証明書のディレクトリを `landlock_read_paths` に入れる」は要らず、従うとワーカーから秘密鍵を読めるようになる

**状態: 未着手（2026-11-29 起票、feat/v0120-docs-cleanup。[B-505](B-505-user-docs-factual-errors.md) の表の「要確認」の行〈`tls.md:352`〉を
分けた。2026-11-29 にコードとカーネルの実験で確かめ、注記は要らず、従うと守りが弱くなることが分かった。veil を Landlock 付きで起動して
証明書を差し替える E2E はまだ。文書はまだ変えていない）**

## 事象

- 次の所が「Landlock を有効にするなら、証明書のディレクトリを `landlock_read_paths` に入れる必要がある」（または同じ前提）と書く。
  - `docs/guide/tls.md:348`・`docs/guide/ja/tls.md:334`。
  - `src/entry.rs:483-485` のコメント。
  - `examples/config.toml:425-427`（「リロードスレッドが cert/key ファイルを再読込するため、証明書ディレクトリを landlock_read_paths に含めるか、
    サンドボックスを無効化する必要がある（HTTP/3 も同条件）」）。
  - `docs/guide/acme.md:89-90`・ja `:79-80`（証明書のディレクトリと `storage_dir` を許可に足す）。
  - `docs/guide/tls.md:369-371`・ja `:354-356` と `examples/container/config.toml:23-26` のコメント、`docs/guide/security.md:428-430`・
    ja `:414-415`。
  - `src/config/loaded.rs:268-274`・`:360-363`・`:546-547` のコメント（Landlock のせいで証明書のリロードに再起動が要る、リロードでは TLS を
    読まない）と、`:356` の info のログ
    「TLS certificates unchanged - restart required for TLS updates」。`auto_reload`・ACME のときは、同じ SIGHUP で TLS のリロードのスレッドが
    証明書を差し替えるので、このログは利用者を誤らせる。
- 一方 `docs/guide/security.md:112-119`・ja `:112-117` と `examples/config.toml:805` は、設定・証明書のリロード・VDS・ACME のスレッドが Landlock の外だと
  書く。[B-219](B-219-seccomp-landlock-worker-threads-only.md)（e07c9a69、v0.10.0）でリロード等のスレッドを意図して Landlock の外に置いてから、
  文書どうしが食い違っている。
- 起動の後に `[tls]` の証明書・鍵・`client_ca` を開くのは、TLS のリロードのスレッドと、ACME のときの発行のスレッド（`veil-acme`。期限の
  確かめで証明書を読み、発行した鍵と証明書を書く。`src/acme/mod.rs:343`・`:375-376`。`src/entry.rs:582` で Landlock より前に作る）だけで、
  どちらも Landlock の外にいる。
  - 起動: main のスレッドが Landlock を掛ける前に読む（`src/entry.rs:222-237` の `load_config` → `src/config/tls_server.rs:97-98`・`:310`、
    HTTP/3 用の PEM は `src/config/loaded.rs:1068-1090`）。
  - リロードのスレッド（`auto_reload` か ACME のとき。`src/entry.rs:487` → `:511` → `src/server.rs:192-222`）は、Landlock を掛ける前
    （`src/entry.rs:871`）に作られ、自分に掛けない。Landlock は `landlock_restrict_self` を呼んだスレッド（`src/security.rs:1699` の main）と、
    その後に作るスレッドにしか掛からない。先に作ったスレッドで自分に掛けるのは、ヘルスチェック・Wasm の tick・Wasm の gRPC の 3 つだけ
    （`src/server.rs:721`・`:549`・`:678`）。
  - SIGHUP のハンドラと管理 API は `TLS_RELOAD_FLAG` を立てるだけ（`src/server.rs:117-127`、`src/proxy/h1.rs:1566-1577`、
    `src/proxy/mod.rs:218-224`。ACME の発行のスレッドも、書いた後に立てる。`src/acme/mod.rs:379`）で、それを読むのはリロードのスレッドだけ
    （`src/server.rs:203`）。設定のリロードは TLS の設定を起動時のまま引き継ぐ（`src/config/loaded.rs:287-289`）。
  - ワーカーは差し替えた設定を ArcSwap から取るだけ（`src/simple_tls.rs:1072`、`src/ktls_rustls.rs:1868`）。HTTP/3 のワーカーは、受け取った
    バイト列を memfd に書いて `/proc/self/fd/<n>` から quiche に読ませる（`src/http3_server/mod.rs:267-295`・`:597-650`）。ファイルのパスから
    読む古い経路（`src/http3_server/upstream.rs:286-311`）には届かない（呼び出し元の `src/listener_workers.rs:614` が必ず PEM を渡す）。
- そのため注記は要らない。逆に、注記に従って秘密鍵のディレクトリを `landlock_read_paths` に入れると、ネットワークに面したワーカー（Landlock の
  中）からも秘密鍵を開けるようになり、静的配信の封じ込めの抜けのようなデータプレーンの不具合に対して、Landlock が鍵を守れなくなる。同梱の
  設定もこの形（`examples/container/config.toml` の `/run/secrets`、`deploy/kubernetes`・helm の `/etc/veil`〈鍵は `/etc/veil/tls`〉、
  `packaging/defaults/security/linux-package.toml`・`linux-container.toml` の `/etc/veil`）。
- 書き直すときに添える条件:
  - 降格する構成（`drop_privileges_user`）では、glibc・musl の `setuid` 等が全スレッドへ配られるので、リロードと ACME のスレッドも降格後の
    利用者で動く。証明書と鍵はその利用者が読める必要がある（root だけが読める鍵は、起動では読めてもリロードでは読めない。
    `docs/guide/security.md:428-433` には書いてある）。ACME では証明書・鍵の置き場所と `storage_dir` にその利用者が書ける必要がある
    （[B-513](B-513-acme-storage-unreadable-after-privilege-drop.md)）。
  - 組み込みの既定の `landlock_read_paths` は `/etc`・`/usr`・`/lib`・`/lib64` で、`landlock_write_paths` の既定の `/var/log`・`/tmp` は読み取りも
    許す（`src/config/compression.rs:939-950`、`src/security.rs:1535-1546`）。鍵が `/etc` の下にあるなら、「入れない方が守れる」が効くのは
    `/etc` 全体を許可から外したときだけ。
  - Landlock は既定では無効（`src/config/compression.rs:608-609`）。有効なのは同梱のパッケージ等の設定と、自分で有効にした構成。
- いつから: 注記は書かれたときから要らなかった。TLS のリロードのスレッドと `entry.rs`（当時は `src/main.rs`。dabb7c18 で移った）・README の注記は F-03（690721b2・550a9612、2026-06-22、
  最初の版は v0.5.0）で入り、リロードのスレッドは当初から Landlock を掛ける前に作られている（どのタグでも `src/entry.rs` の中の順は同じ）。
  `examples/config.toml` の注記も 690721b2 で入り（当時は最上位の `config.toml`。3fe8833d〈2026-07-05〉で `examples/` へ移った）、79e20020
  （2026-07-11、[F-105](../features/F-105-http3-cert-hot-reload.md)）で今の文になった。`acme.md` の注記は d655d49e（2026-10-12、v0.8.0）で入り、
  `tls.md` の注記は fe47801a（2026-10-05）で README から移った。

## 確かめたこと（2026-11-29）

- この端末のカーネル（Linux 6.8.0-149、Landlock ABI 4）で、veil と同じ handled（ABI 4 では EXECUTE から TRUNCATE までの 15 ビット。
  `src/security.rs:1538-1546`・`:1566`・`:1570`）と読み取りのビット（READ_FILE・READ_DIR）の ruleset を Python から掛けて試した（台本は
  `B-508/landlock_probe_veilmask.py`。批評は handled を READ_FILE・READ_DIR・WRITE_FILE・EXECUTE に絞った別の台本〈`critic/bin/ll_probe.py`〉で
  同じ結果を得た）。
  - 掛けたスレッドと、掛けた後に作ったスレッド: 許可の外の read は EACCES。stat は掛けたスレッドでだけ試し、通った。
  - 掛ける前に作ったスレッドと、それが掛けた後に作った子: 読める。
  - 掛ける前に作ったスレッドが同じ ruleset を自分に掛けた後: EACCES。
  - memfd の `/proc/self/fd/<n>`: `/proc` を許していなくても開ける（`/proc/self/status` は EACCES）。
- veil を Landlock 付きで起動して証明書を差し替える E2E は回していない。古いカーネル（ABI 1〜3）も確かめていない（スレッド単位で掛かるのは
  ABI 1 から同じはず。推測）。
- `tests/` に Landlock を有効にする試験は 1 本も無い（B-219 で足したのは seccomp の `test_b219_seccomp_on_every_thread`
  〈`tests/e2e_tests/security_audit.rs:146-191`〉だけ）。証明書のリロードの試験（`tests/standalone_e2e.rs` の F-180、
  `tests/standalone/protocol_parity_tests.rs` の F-312・F-314）は `[security]` を持たない。Landlock を使う
  `tools/container_security/fixtures/veil-config.toml` と `examples/container/e2e.sh` は証明書の置き場所を許可に入れているので、注記が要るかを
  区別できない。
- 確かめの全文と実験の台本は `docs/artifacts/v0120-docs/verify-tickets/`（`b508.txt`・`B-508/`・`critic.txt`・`critic/`。批評の台本は
  `critic/bin/ll_probe.py`、管理 API の実験は `critic/admin/`）。

## 改修案

- 文書・コメント・ログの文を直す。`tls.md`（英日）の注記を消し、「証明書と鍵は、起動時にはサンドボックスの前に、リロードでは Landlock の外の
  スレッドが読むので、`landlock_read_paths` に入れなくてよい。入れなければワーカーから秘密鍵を読めない」と書き、上の条件（降格する構成の
  ファイルの権限、既定の `/etc` の許可、Landlock は既定で無効）を添える。[B-514](B-514-landlock-outside-threads-offload-pool.md) を直すまでは、
  gRPC の VDS をホスト名で指すと offload のプールが Landlock の外にでき、ワーカーが offload するファイル操作（静的配信の開き直し等）は許可の外の
  鍵も開けるので、その条件も添えるか、B-514 を先に直す。事象に挙げたほかの所も揃える（`src/config/loaded.rs:356` のログは、
  TLS のリロードのスレッドがあるときは出さないか、文を変える）。
- 同じ変更で、B-219 の受け入れ条件（`B-219-seccomp-landlock-worker-threads-only.md:39-40`。制御プレーンのスレッドから許可の外のパスを開いて
  EACCES、例として TLS のリローダの経路）を、同じチケットの修正（`:48-51`。リロード等は Landlock の外）に合わせて直す。
- 同梱の設定（`examples/container/config.toml` の `/run/secrets`、k8s・helm・パッケージの `/etc/veil`）から鍵の置き場所を外すかは、証明書
  以外に要るもの（設定・ページ等）を確かめてから決める。
- 試験: 自己完結型 E2E を `tests/standalone/protocol_parity_tests.rs` に足す（`#[cfg(all(target_os = "linux", feature = "http3"))]`。
  `h3_get_tls`・`replace_server_cert`・`tls_client_config` が使える）。`cargo test --test standalone_e2e --features full` と `full,epoll` で回す。
  - 飛ばし方: `landlock_create_ruleset(NULL, 0, LANDLOCK_CREATE_RULESET_VERSION)` が 1 未満なら飛ばす。tempdir が `/etc`・`/usr`・`/lib`・
    `/lib64` の下にあるときも飛ばす。
  - 設定: tempdir に証明書と鍵を置く。`enable_landlock = true`、`landlock_read_paths` は既定のまま、`landlock_write_paths = []` を明示する
    （既定の `/tmp` は読み取りも許すので、外さないと素通りの合格になる）。ログは標準出力にする（ファイルに書くと親のディレクトリが書き込みの
    許可に足される。`src/entry.rs:806-826`）。`[tls] auto_reload = true`、`ktls_enabled = false`。TLS のリスナーは `[server] listen`（h2 と
    HTTP/1.1）と `[[listener]] tls = true, http2 = false`、`[http3] enabled = true`。
  - 対照: 証明書のディレクトリを根にした File のルートを置き、ワーカーが証明書を返せないこと（200 にならず PEM も返らない）と、ログの
    「Landlock filesystem restrictions applied」で、Landlock が効いていることを示す。
  - 確かめ方: 新しい証明書の DER と、HTTP/1.1・HTTP/2（ALPN が h2 になったことも見る）・HTTP/1.1 だけのリスナー・HTTP/3（毎回新しい
    `ClientConfig` にして、セッションの再開で古い証明書が見えないようにする）の相手の証明書を比べる。20 秒の期限で全部が新しい DER になるまで
    回し、ログに「TLS certificate reload failed」「TLS certificate reload (SIGHUP) failed」（SIGHUP・管理 API の経路。`src/server.rs:207`）
    「Permission denied」が無いことも見る。
  - 引き金: ファイルの変更（`reload_interval_secs = 1`）と SIGHUP（`reload_interval_secs = 3600` で起動して定期の確かめと分ける）。任意で
    `POST /__admin/tls/reload` と `enable_seccomp = true`（同梱の `linux-package.toml` と同じ組み合わせ）。
- リロードのスレッドにも Landlock を掛ける案は採らない。全体の ruleset を掛けると、証明書のディレクトリを許可に入れないとリロードが失敗し続け
  （stat は通るので変化は見え、間隔ごとに error が出る。`src/tls_reload.rs:451-459`・`:489`）、入れるとワーカーにも鍵を見せる。掛けるなら
  リロードの専用の狭い ruleset にする（`landlock_create_ruleset`・`landlock_add_rule` は seccomp の許可に無いので、seccomp の前に main で
  作る）。これは Landlock の外のスレッドの見直し（[B-514](B-514-landlock-outside-threads-offload-pool.md)）で扱う。

## 関連

- [B-505](B-505-user-docs-factual-errors.md)（表の `tls.md:352` の行）
- [B-219](B-219-seccomp-landlock-worker-threads-only.md)（seccomp・Landlock を背景のスレッドにも掛けた。Landlock は TSYNC が無いので一部だけで、
  リロード等は外に置いた）
- [B-513](B-513-acme-storage-unreadable-after-privilege-drop.md)（降格と ACME）
- [B-514](B-514-landlock-outside-threads-offload-pool.md)（Landlock の外で動くスレッド）
- [B-511](B-511-tls-reload-ok-without-reloader.md)（リロードのスレッドが無いと、SIGHUP・管理 API で証明書が替わらない）
