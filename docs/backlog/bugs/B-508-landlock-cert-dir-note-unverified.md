# B-508: Landlock を有効にしたときに証明書のディレクトリを `landlock_read_paths` に入れる、という `tls.md` の注記が要るかを E2E で確かめる

**状態: 未着手（2026-11-29 起票、feat/v0120-docs-cleanup。[B-505](B-505-user-docs-factual-errors.md) の表の「要確認」の行〈`tls.md:352`〉を
分けた。文書はまだ変えていない）**

## 事象

- `docs/guide/tls.md:348`・`docs/guide/ja/tls.md:334` は「Landlock のサンドボックスを有効にするなら、証明書のディレクトリを
  `landlock_read_paths` に入れる必要がある」と書く。`src/entry.rs:483-485` のコメントも同じ趣旨。
- 証明書のリロードのスレッド（`auto_reload = true` か ACME のとき。`src/entry.rs:487` → `:511` の `server::spawn_tls_reloader`）は、Landlock を
  掛ける前（`src/entry.rs:871` の `apply_security_restrictions`）に起動する。`landlock_restrict_self` は呼んだスレッドと、その後に作るスレッドにしか
  掛からない（`src/security.rs:1706-1709`。先に作られた制御プレーンのスレッドのうち、ファイルを使わないもの〈ヘルスチェック・Wasm の tick・
  Wasm の gRPC〉だけが自分に掛け直す）。そのため、リロードのスレッドは `landlock_read_paths` の外の証明書も読める見込み（注記は要らない）。
- ただし、リロードで証明書を読むのが本当にそのスレッドだけか（SIGHUP の経路・ワーカー・HTTP/3 の作り直しで読むものが無いか）は確かめていない。

## 改修案

- E2E: Landlock を有効にし、証明書を `landlock_read_paths` の外に置いて、`auto_reload = true` のリロード（ファイルの変更と SIGHUP）で
  HTTP/1.1・HTTP/2・HTTP/3 が新しい証明書を返すかを確かめる（`tests/security` か自己完結型 E2E。Landlock の無いカーネルでは飛ばす）。
- 結果に合わせて `tls.md`（英日）の注記を消すか直し、`src/entry.rs:483-485` のコメントも揃える。
- リロードのスレッドが Landlock の外にいること自体を守りの穴と見るなら、別のチケットにする（そのスレッドにも Landlock を掛けるなら、
  証明書のディレクトリを `landlock_read_paths` に入れる必要が出て、今の注記が正しくなる）。

## 関連

- [B-505](B-505-user-docs-factual-errors.md)（表の `tls.md:352` の行）
- [B-219](B-219-seccomp-landlock-worker-threads-only.md)（seccomp・Landlock はワーカーのスレッドにだけ掛かる）
