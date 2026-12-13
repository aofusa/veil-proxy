# F-344: 同梱の設定の Landlock の許可から、秘密鍵の置き場所を外す

**状態: 実装済み（2026-12-13、fix/v0120-startup-sandbox。2026-12-06 起票。[B-508](../bugs/B-508-landlock-cert-dir-note-unverified.md) で、証明書と鍵は `landlock_read_paths` に入れなくてよいと分かったため、同梱の設定の許可を見直す）**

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

## ワーカーが開くファイル（2026-12-13 に確かめた）

鍵の置き場所は動かさず（外部の契約を変えない）、許可からディレクトリを外す方を採った。そのために、Landlock の中のスレッド
（ワーカー・offload の FS のプール・ヘルスチェック・静的配信の監視等）が要求の処理で開くものと、設定のロード（起動はサンドボックスの前の
main、リロードは Landlock の外のスレッド）で読むものを分けた。前者とシステムの実行時のパスだけを許可に残す。

ワーカー側（許可が要る）:

- File のルートのファイル: 登録したルートの dirfd からの `openat2(RESOLVE_BENEATH)`（`src/cache/resolve.rs` の `raw_openat2`、
  開けないときの `open`）、`src/static_response.rs:224`・`src/proxy/sendfile.rs:242`・`src/cache/static_file.rs`・
  `src/cache/content_cache.rs`・`src/cache/file_cache.rs`・`src/cache/mod.rs` の読み込み（offload のプールでも Landlock の中。B-514）。
  Landlock は開いたファイルの実体の祖先で判定するので、dirfd を Landlock の前に開いていてもルートのディレクトリの許可が要る。
- 要求のバッファリングの一時ファイル（`[route.buffering] disk_buffer_path`。`src/buffering/handler.rs:93`、読み戻しは
  `src/proxy/buffered.rs:660`）。同梱の設定は `/var/tmp/veil` を書き込みの許可に入れている。
- API ライブラリのアップロードの一時ファイル（`[api] upload_tmp_dir`。書き込みの許可へ自動で足す `src/entry.rs:1043`）。
- ディスクのキャッシュ（`src/proxy/cache_lookup.rs:443`）は今は本番で使わない（F-355）。同梱の設定の `/var/cache/veil` はそのまま。
- 名前解決: 上流・L4 の上流のホスト名は offload のプールの `getaddrinfo`（`src/runtime/dns.rs:58`・`src/l4/proxy.rs:156`）、
  ヘルスチェックは自分のスレッド（`src/upstream.rs:154`）。`/etc/resolv.conf`・`/etc/hosts`・`/etc/nsswitch.conf` と NSS の共有ライブラリ。
- 共有ライブラリ（NSS の dlopen 等）: `/lib`・`/lib64`・`/usr`。
- HTTP/3 のワーカーの証明書と鍵は memfd（`/proc/self/fd/N`。`src/listener_workers.rs:757-777` → `src/http3_server/mod.rs:279`）。
  ファイルの置き場所は開かない（今の同梱の設定も `/proc` を許可に入れずに動いている）。
- ログのファイルはロガーのスレッド（Landlock の外）が書く。親のディレクトリは書き込みの許可へ自動で足す（`src/entry.rs:1009`）。

設定のロードで読む（許可が要らない）:

- 設定のファイル（`read_config_text` `src/config/loaded.rs:423`）。
- `[tls]` の証明書・鍵・`client_ca`（`src/config/tls_server.rs:97-98`・`:310`。リロードは `src/tls_reload.rs` の外のスレッド）。
- `[tls_client] ca`・上流の mTLS の `tls_ca`・`tls_client_cert`・`tls_client_key`（`src/trust_store.rs:267`・`:302`、
  `src/upstream_tls.rs:132`・`:261-265`）。`"system"` はサンドボックスの前に読み、後からは読まない（`src/trust_store.rs:218`）。
- `[route.jwt] jwks_path`（`src/route_traffic.rs:903`）、`mode = "memory"` の File の本体と圧縮済みの兄弟（`src/config/loaded.rs:2123`・`:2135`）。
- Proxy-Wasm のモジュール・`data_files`・AOT のキャッシュ（`src/wasm/registry.rs:310`・`:377`）。
- VDS の `token_file`・mTLS のファイル（VDS のスレッド、外。`src/vds.rs:526`・`src/vds_grpc.rs:303`）、ACME のアカウント鍵・証明書・鍵
  （発行のスレッド、外。`src/acme/mod.rs`）。

`/etc/veil` の下でワーカーが要求の処理で開くものは無い（利用者が File のルートを `/etc/veil` の下に向けた場合を除く）。

## 修正

- 同梱の設定の `landlock_read_paths`（書き込みの許可は変えていない）:

| 設定 | 前 | 後 |
|---|---|---|
| `packaging/defaults/security/linux-package.toml`（deb・rpm・tarball の生成物） | `"@WWW_PATH@", "/etc/veil", "/var/cache/veil", "/var/tmp/veil", "/etc/resolv.conf", "/etc/hosts", "/etc/nsswitch.conf", "/lib", "/lib64", "/usr"` | `"/etc/veil"` を外した |
| `packaging/defaults/security/linux-container.toml` と生成物 `packaging/container/config.toml`（`tools/release/render-defaults.sh container DIR` で作り直した） | `"/var/www", "/var/cache/veil", "/var/tmp/veil", "/etc/veil", "/etc/resolv.conf", "/etc/hosts", "/etc/nsswitch.conf", "/lib", "/lib64", "/usr"` | `"/etc/veil"` を外した |
| `examples/container/config.toml` | `"/var/www", "/etc/veil", "/run/secrets", "/etc/resolv.conf", "/etc/hosts", "/etc/nsswitch.conf", "/lib", "/usr"` | `"/etc/veil"`・`"/run/secrets"` を外した |
| `deploy/kubernetes/base/config.toml` | `"/etc/veil", "/etc/resolv.conf", "/etc/hosts", "/etc/nsswitch.conf", "/etc/ssl", "/lib", "/usr"` | `"/etc/veil"` を外した |
| `deploy/helm/veil/templates/_helpers.tpl`（既定の設定） | `"/var/www", "/etc/veil", "/etc/resolv.conf", "/etc/hosts", "/etc/nsswitch.conf", "/etc/ssl", "/lib", "/usr"` | `"/etc/veil"` を外した |
| `examples/config.toml` の `[security]` の例（3 か所。コメント） | `"/etc/veil"` を含む | `"/etc/veil"` を外し、鍵を入れない理由と警告を書いた |
| `packaging/defaults/security/linux-user.toml` | 鍵のディレクトリを含まない | 変えていない |

  各設定のコメントに、`/etc/veil`（と `/run/secrets`）を入れない理由と、そこから静的ファイルを配信するなら足すことを書いた。
  Kubernetes・Helm の `"/etc/ssl"` は鍵の置き場所ではないので残した（同梱のイメージに `/etc/ssl/private` は無い想定。確かめていない）。
- 起動時の警告（`src/config/sandbox_paths.rs` の `landlock_private_key_warnings`。Linux だけ）: Landlock が有効で、秘密鍵
  （`[tls] key_path`・任意の深さの `tls_client_key`・`[vds] client_key`・`[acme] enabled = true` のときの `storage_dir`〈`acme` feature〉）が
  `landlock_read_paths`・`landlock_write_paths`（読み取りも許す）の項目の下にあると、鍵のディレクトリごとに 1 回、
  `Landlock: workers can read the private key in <dir> (<keys>) through "<entry>" in landlock_read_paths. …` を出す。
  起動は `load_config`（`warn!`。`src/config/loaded.rs`）、`veil -t` は `test_config_for_startup`（`veil: warning:`。`src/config/cli.rs`）。
  誤りにはしない。リロードでは出さない（ruleset は起動で決まる）。要求の経路には何も足していない。
  - 比べるのは実体のパス（相対パスは起動時のカレントディレクトリから、シンボリックリンクと `..` を解決。まだ無いパスは在る一番深い祖先から）。
    Landlock の規則も、許可のパスを開いた先の inode に付き、開くファイルも実体で判定されるため。比較はパスの要素単位
    （`/srv/veil` は `/srv/veil-tls` を含まない）。
  - 省略した `landlock_read_paths` は既定（`/etc` を含む）として見て、文に `(the default list)` と付ける。
  - 見ないもの: 自動で足す書き込みの許可（ログ・UDS・アップロードの置き場所）、メッシュのデータプレーンの鍵（環境変数と制御プレーン）。
- 文書（英日）: `security.md`（Landlock の節の例・鍵の段落・Linux のパッケージの節）、`tls.md`（注意・コンテナの例）、`container.md`、
  `kubernetes.md`、`packaging/README.md`（日本語のみの文書）。`/etc/veil` の直下などの許可から外したディレクトリから静的ファイルを配信する
  なら、そのディレクトリを `landlock_read_paths` に足すことを書いた。F-339 の表に `**動きの変更**` の行を足した。

## 確認

aofish（WSL2 Ubuntu、カーネル 6.6.87.2-microsoft-standard-WSL2。`CONFIG_SECURITY_LANDLOCK=y`、`CONFIG_LSM` の先頭が landlock）、2026-12-13。

- 単体テスト（`src/config/sandbox_paths.rs` の `landlock_key_tests`。パスの比べ方だけで、Landlock は掛けない）:
  - `key_under_an_entry_is_reported_once_per_directory`（鍵とその兄弟の鍵が 1 回にまとまる・許可の外なら出ない・`enable_landlock = false` なら出ない）
  - `route_keys_write_paths_and_the_default_list_are_reported`（ルートの `tls_client_key`・`[upstreams.*]`・`[vds] client_key`、
    書き込みの許可、省略した既定の許可〈`(the default list)`〉）
  - `entries_and_keys_are_compared_as_real_paths`（許可のシンボリックリンク・鍵のディレクトリのシンボリックリンク・要素単位の前方一致
    〈`/srv/veil` と `/srv/veil-tls`〉・相対パス・`..`・まだ無いパス）
  - `acme_storage_dir_is_a_key_directory`（`acme` feature。有効なときだけ、既定の置き場所も）
  - `bundled_linux_configs_do_not_let_workers_read_private_keys`（同梱の 7 つの設定〈パッケージ・利用者・コンテナの雛形、生成物、
    コンテナの例、Kubernetes、Helm の既定〉の `[security]` を読み、鍵の置き場所〈`/etc/veil/ssl`・`/etc/veil/tls`・`/etc/veil`・
    `/run/secrets`〉で警告が 0 件。`/etc/veil` を戻すと 1 件出ることも確かめる）
  - `cargo test --lib --features full -- vds:: config:: legacy_bin_tests:: static_response::` で 5 件とも通った（385 passed）。
    feature を絞った 3 つの `cargo test --lib` でも `acme` 以外の 4 件が通った（B-607 の確認を見る）。
- 自己完結型 E2E（`tests/standalone/protocol_parity_tests.rs`。Linux と `http3`）。どれも Landlock を本当に掛けて動いた（`landlock_started` は
  ログの `Landlock filesystem restrictions applied` を確かめ、掛けられないときは `skipped: Landlock is not available here` を出して抜ける。
  どの回にも出ていない）:
  - `f344_private_key_under_a_landlock_path_is_warned`: 証明書のディレクトリを `landlock_read_paths` に足すと、起動のログに警告が 1 回
    （`through "<dir>" in landlock_read_paths`）、ワーカーが `/certdir/server.key` を 200 で返す（許可のとおり鍵が読める）。`veil -t` は成功し、
    `veil: warning: …` を 1 回出す。許可から外すと `veil -t` は何も出さない。
  - `b508_landlock_does_not_need_the_certificate_directory`・`…_sighup`（既存。鍵の警告が出ないことを足した）: 証明書のディレクトリを
    許可に入れなくても TLS の起動・リロード（ファイルの変更の検知・SIGHUP）が通り、ワーカーは鍵を返せない。
  - `--features full` と `--features full,epoll` で、それぞれ 4 件とも通った。
- `cargo clippy --all-targets --features full -- -D warnings`・`--no-default-features` は警告なし。
- 生成物 `packaging/container/config.toml` は `bash tools/release/render-defaults.sh container <dir>` で作り直したものと同じ。
- 確かめていないこと: Docker のイメージ・Kubernetes・Helm・deb/rpm に入れての起動（Docker を使えない）。同梱の設定は、上の単体テストが
  中の `[security]` を読んで確かめるだけ。

## 残り

- 試験のための設定（`docker/assets/conf.d/config.toml`・`tools/release/image-smoke.sh` の中の設定・`tools/container_security/fixtures/veil-config.toml`）は
  まだ `/etc/veil` を許可に入れていて、鍵も `/etc/veil/ssl` に置くので、起動時に新しい警告が出る（失敗にはならない。警告で落とす台本は無い）。
  どれも Docker でしか動かせず、ここでは確かめられないので変えていない。
- VDS の制御プレーンからのルートが Landlock の外で任意のファイルを読ませられる件は [B-657](../bugs/B-657-vds-snapshot-reads-files-outside-landlock.md)。

## 追記（2026-12-13、wave14 のレビューの 2 回目）

- 警告の助言が「配信するディレクトリだけに置き換える」だけで、いちばん多い出どころ（既定の許可の `"/etc"`）に従うと
  `/etc/resolv.conf`・`/etc/hosts`・`/etc/nsswitch.conf` まで外れ、Landlock の中の名前解決（offload のプール・ヘルスチェック）が
  引けなくなる、という指摘を受けた。助言を「ワーカーが要るパス（配信するディレクトリ・キャッシュと一時ディレクトリなど）に置き換える」に
  し、鍵を覆う許可が名前解決のファイルを覆う（書かれたとおりの祖先か実体の祖先）ときは、覆うファイルの名前を挙げて残すよう足した
  （`, and keep /etc/resolv.conf, /etc/hosts and /etc/nsswitch.conf listed because name resolution reads them inside the sandbox`）。
  単体テスト: `route_keys_write_paths_and_the_default_list_are_reported`（既定の許可の文に付く・一時ディレクトリの許可には付かない）、
  `the_name_resolution_hint_names_only_the_covered_files`（鍵を覆わない `/etc` では付かない・`/` では付く・名前の並べ方）。
- `docs/guide/configuration.md`（英日）の `[security]` の例が `landlock_read_paths = ["/etc/veil", "/usr", "/lib", "/lib64"]` のまま
  だった。security.md と同じ並び（配信するディレクトリ・名前解決の 3 つのファイル・`/usr`・`/lib`・`/lib64`）にした。`docs/`・
  `examples/` のほかの例は、鍵のディレクトリを含まず、名前解決のファイルを含む（`tls.md` のコンテナの例は配信するディレクトリだけを
  書き、残りを `examples/container/config.toml` へ案内する）。
- `docs/`・`examples/` の外では、性能の計測の設定（`tools/perf/gen_configs.sh` と生成物 `tools/perf/configs/*.toml`）が `/etc/veil` を
  許可に入れていて、鍵も `/etc/veil/ssl` に置くので、Landlock を有効にした計測では起動時に警告が出る（失敗にはならない。
  計測の設定を変えると計測の条件が変わるので、変えていない。持ち主に判断を頼む）。
