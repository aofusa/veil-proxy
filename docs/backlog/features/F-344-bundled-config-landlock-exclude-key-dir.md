# F-344: 同梱の設定の Landlock の許可から、秘密鍵の置き場所を外す

**状態: 未着手（2026-12-06 起票。[B-508](../bugs/B-508-landlock-cert-dir-note-unverified.md) で、証明書と鍵は `landlock_read_paths` に入れなくてよいと分かったため、同梱の設定の許可を見直す）**

## 背景

- 証明書と鍵の読み込みは、起動ではサンドボックスの前、リロードでは Landlock の外のスレッドが行う（B-508・[B-514](../bugs/B-514-landlock-outside-threads-offload-pool.md)）。
  どちらも `landlock_read_paths` の許可を使わない。
- ところが同梱の設定は、鍵の置き場所を許可に入れている。コンテナの `/run/secrets`（`examples/container/config.toml`）、Kubernetes・Helm の
  `/etc/veil`（鍵は `/etc/veil/tls`）、パッケージの `/etc/veil`（`packaging/defaults/security/linux-package.toml`・`linux-container.toml`）。
  Landlock は許可したディレクトリの子だけを除外できないので、ネットワークに面したワーカーが秘密鍵のファイルを開ける状態になっている。
  データプレーンの不具合（静的配信の封じ込めの抜け等）が起きたとき、Landlock が鍵を守れない。誰もワーカーに鍵を読ませたくない。

## 先に確かめること

- ワーカーが `/etc/veil` の下で何を読むか（設定ファイルは起動で読むので不要のはず。ページ・`htpasswd` 等の認証のファイル・Proxy-Wasm のモジュール・
  `client_ca`・上流の mTLS の PEM・ルートごとのファイル）。ワーカーがリクエストの処理で開くファイルだけを許可に残す。
- `/etc/veil` を許可から外せない構成（設定とページと鍵を同じ所に置く利用者）の扱い。ファイル単位の許可（Landlock は個々のファイルにも許可の規則を
  付けられるが、置き換え〈rename〉で別の inode になると規則が外れる）か、鍵を別のディレクトリ（例: `/etc/veil/tls` ではなく `/etc/veil-tls`）に移す。
- Kubernetes の Secret の更新は `..data` の付け替えなので、鍵の置き場所を許可から外す分にはリロードに影響しない（リロードは Landlock の外）。

## 範囲

- `packaging/defaults/security/*.toml` と生成物 `packaging/container/config.toml`（`tools/release/render-defaults.sh` で同期）、
  `examples/container/config.toml`、`deploy/kubernetes/`・Helm のチャートとマニフェスト、`docs/guide/`（英日。tls・security・container・kubernetes）。
- 鍵の置き場所を `/etc/veil` の外へ移すなら、パッケージの配置・unit の `ReadOnlyPaths`・文書の手順を同じ変更で直す（外部の契約の変更なので
  リリースノートに書く）。
- 試験: Landlock 付きの同梱の設定で、ワーカーから鍵が読めないこと（静的配信のルートで鍵のパスが 200 にならない）と、リロードが通ることの E2E。
