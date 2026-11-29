# B-507: 特権の降格の後に TCP のリスナーを bind するので、root で起動して `drop_privileges_user` で降格すると 1024 未満のポートを開けない

**状態: 未着手（2026-11-28 起票、feat/v0120-docs-cleanup。[F-341](../features/F-341-user-docs-structure.md) で `[security]` の説明を
`security.md` へ移した後の独立のレビュー〈Gemini のクォータが尽きたので Claude のレビュー〉の指摘を、コードで確かめた。root で起動しての再現はまだ）**

## 事象

- `src/entry.rs:756` で `drop_privileges` を呼び、その後の `src/entry.rs:1097` の `listener_workers::spawn_tcp_listener` が、各ワーカーの
  スレッドで `WorkerListenerSource::obtain` → `server::create_listener`（`src/listener_workers.rs:93-100`）を呼んで bind する。
- `drop_privileges`（`src/system.rs:580`）は `setgroups(0)`・`setgid`・`setuid` だけで、`PR_SET_KEEPCAPS` も capability の付け直しもしない。
  root から全 UID を非 0 にすると、カーネルは permitted・effective・ambient の capability を全部消す（capabilities(7)）。サンドボックスの
  `keep_capabilities`（`CAP_NET_BIND_SERVICE` を残す。`src/security.rs:2830`）は降格の後の締め付けなので、消えた capability は戻らない。
- そのため、root で起動して `drop_privileges_user` を設定した構成（deb・rpm の `render-defaults.sh linux-package` の `[security]`。
  `contrib/systemd/veil.service` は root で起動し `AmbientCapabilities=… CAP_NET_BIND_SERVICE` を付ける）に `listen = "0.0.0.0:443"` を足すと、
  bind が `EACCES` になると見込まれる。既定の設定（`127.0.0.1:8080`）では表に出ない。HTTP/3（UDP）のソケットも降格の後に bind する
  （`src/entry.rs:1406` の `spawn_http3_listener` → `src/listener_workers.rs:568-575`）。UDS のリスナーも降格の後（`spawn_tcp_listener` の中で
  1 回だけ bind）。`[[l4]]` の TCP・UDP のリスナーも降格の後（`src/entry.rs:1434` の `spawn_l4_listeners` → 各ワーカーの
  `server::create_listener`・`src/l4/udp.rs`）。降格の前に bind するのは ACME の HTTP-01 のリスナー（`src/entry.rs:208` の
  `acme::bootstrap`。既定は `0.0.0.0:80`）だけ。BSD も同じ順（BSD には capability が無いので、root から降格すると
  1024 未満を bind できない。FreeBSD の `mac_portacl(4)` 等の OS の設定を除く）。
- 降格しない構成のケイパビリティの締め付け（`apply_sandbox_lockdown`）は `enable_sandbox = true` のときだけ走る。
  `sandbox_keep_capabilities`・`sandbox_drop_capabilities` が両方空（既定）なら何も落とさない（`src/security.rs` の `apply_capabilities`。
  `keep_capabilities = ["CAP_NET_BIND_SERVICE"]` を持つのは試験だけが使う `recommended_sandbox_config()`〈`src/security.rs:2796`〉で、
  設定からは使われない）。
- Docker のコンテナの中（`--network host` を除く）は表に出ない: Docker がコンテナのネットワークの名前空間に
  `net.ipv4.ip_unprivileged_port_start=0` を置くので、降格した `nonroot` も 443 番を bind できる（`tools/release/image-smoke.sh` が
  `drop_privileges_user = "nonroot"` で 80・443 を確かめている）。出るのはホストに入れたパッケージ（deb・rpm・BSD）と、ホストの
  ネットワークのコンテナ。
- `security.md` は「root で起動してリスナーを作ってから降格する」と書き、`Cannot Bind to Privileged Ports` の対処に systemd の
  `AmbientCapabilities=CAP_NET_BIND_SERVICE` を挙げていた（root で起動して降格する構成では効かない）。コードのコメント（`src/entry.rs:752-755`）と
  `examples/config.toml` の `[security]` は「特権ポートには CAP_NET_BIND_SERVICE を付与するか、降格を無効にする」と書いている。

## 改修案

- 降格の前に、特権ポートの TCP・UDP のリスナー（HTTP・HTTP/3・`[[l4]]`）を main のスレッドで（ワーカーの数だけ `SO_REUSEPORT` の
  ソケットを）bind して fd をワーカーへ渡す。
  リロードはリスナーを開き直さないので、起動時に開けば足りる。もう 1 つの案は `PR_SET_KEEPCAPS` と、降格の後でワーカーを作る前に
  `CAP_NET_BIND_SERVICE` だけを permitted・effective に戻すこと（capability を 1 つ残すぶん面が広い）。
- 集約（`concentrate_connections`）の CBPF の付け替えと、グループの添字とワーカーの順の一致（AGENTS.md）を崩さない。
- 試験: root で起動する E2E（`tests/security`）で、`drop_privileges_user` と 443 番の listen を組み合わせて起動できること。
- 直したら `docs/guide/security.md`（英日）の特権ポートの注意と `Cannot Bind to Privileged Ports` を直す。

## 文書の今の扱い

`docs/guide/security.md`（英日）は今の挙動を書く（feat/v0120-docs-cleanup）: veil は降格の後でリスナー（HTTP の TCP・UDS・HTTP/3 の
UDP と `[[l4]]` の TCP・UDP）を bind する（降格の前は ACME の HTTP-01 のリスナーだけ）。1024 未満のポートには、Linux では次のどれか。
(1) 非特権のユーザーで `CAP_NET_BIND_SERVICE` を持たせて起動する（バイナリへの `setcap`、または systemd の `User=` と
`AmbientCapabilities=`。`drop_privileges_user` は設定しない。systemd では `CapabilityBoundingSet=`・`AmbientCapabilities=` を
`CAP_NET_BIND_SERVICE` だけにする〈同梱の unit の `CAP_SYS_ADMIN`・`CAP_SETUID`・`CAP_SETGID` が残るため〉。seccomp・Landlock は
使えるが、`enable_sandbox` は `CAP_SYS_ADMIN` が要るので使えない）。(2) root のまま動かす（`enable_sandbox` で
`sandbox_keep_capabilities` を指定するなら `CAP_NET_BIND_SERVICE` を入れ、`sandbox_drop_capabilities` には入れない）。
(3) 1024 以上のポート。BSD は降格しないか、1024 以上のポートか、OS の予約ポートの設定。

「リスナーを bind してから降格する」と書いていた所も、同じブランチで今の順（降格してから bind する）に直した。直したら、これらも
元に戻すかを見る: `packaging/defaults/security/{linux-package,linux-container,freebsd-package,openbsd-package,netbsd-package}.toml` の
先頭のコメント（生成物の `packaging/container/config.toml` も）、`packaging/defaults/www/quickstart.html`、`docs/guide/container.md`（英日）、
`contrib/systemd/veil.service` のケイパビリティの注記、`packaging/README.md` の「systemd ユニットの設計上の注意」、`docs/guide/configuration.md`
（英日）の HTTP から HTTPS へのリダイレクトの注意事項（80 番）、`examples/config.toml` の `[security]` と `src/entry.rs:752-755` の特権の降格の
コメント。

## 関連

- [B-250](B-250-sandbox-capabilities-bounding-set-only.md)（サンドボックスの capability の削除）
