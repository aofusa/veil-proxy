# F-345: Landlock の外に残すスレッド（設定と証明書のリロード・ACME の発行）に、専用の狭い ruleset を掛ける

**状態: 未着手（2026-12-06 起票。[B-514](../bugs/B-514-landlock-outside-threads-offload-pool.md) の改修案から。[B-508](../bugs/B-508-landlock-cert-dir-note-unverified.md) の確かめで、リロードのスレッドに全体の ruleset を掛ける案は採らないと決めた）**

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
