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
  bind が `EACCES` になると見込まれる。既定の設定（`127.0.0.1:8080`）では表に出ない。HTTP/3（UDP）のソケットの bind の位置は未確認。
  ACME の HTTP-01 のリスナーは降格の前に bind する。
- `security.md` は「root で起動してリスナーを作ってから降格する」と書き、`Cannot Bind to Privileged Ports` の対処に systemd の
  `AmbientCapabilities=CAP_NET_BIND_SERVICE` を挙げていた（root で起動して降格する構成では効かない）。コードのコメント（`src/entry.rs:752-755`）と
  `examples/config.toml` の `[security]` は「特権ポートには CAP_NET_BIND_SERVICE を付与するか、降格を無効にする」と書いている。

## 改修案

- 降格の前に、特権ポートの TCP・UDP のリスナーを main のスレッドで（ワーカーの数だけ `SO_REUSEPORT` のソケットを）bind して fd をワーカーへ渡す。
  リロードはリスナーを開き直さないので、起動時に開けば足りる。もう 1 つの案は `PR_SET_KEEPCAPS` と、降格の後でワーカーを作る前に
  `CAP_NET_BIND_SERVICE` だけを permitted・effective に戻すこと（capability を 1 つ残すぶん面が広い）。
- 集約（`concentrate_connections`）の CBPF の付け替えと、グループの添字とワーカーの順の一致（AGENTS.md）を崩さない。
- 試験: root で起動する E2E（`tests/security`）で、`drop_privileges_user` と 443 番の listen を組み合わせて起動できること。
- 直したら `docs/guide/security.md`（英日）の特権ポートの注意と `Cannot Bind to Privileged Ports` を直す。

## 文書の今の扱い

`docs/guide/security.md`（英日）は今の挙動を書く（feat/v0120-docs-cleanup）: veil は降格の後で TCP のリスナーを bind するので、1024 未満の
ポートには、veil を非特権のユーザーで `CAP_NET_BIND_SERVICE` を持たせて起動する（バイナリへの `setcap`、または systemd の `User=` と
`AmbientCapabilities=`。このとき `drop_privileges_user` は要らない）か、`drop_privileges_user` を設定しないか、非特権のポートを使う。

## 関連

- [B-250](B-250-sandbox-capabilities-bounding-set-only.md)（サンドボックスの capability の削除）
