# B-520: ルートに書いた上流の mTLS は、kTLS の設定を読み込み中の設定ではなく `CURRENT_CONFIG`（前の設定）から読む

**状態: 修正済み（2026-12-06、fix/v0120-startup-config。2026-11-30 起票。[B-516](B-516-route-backend-build-failure-falls-through.md) の計画でコードを読んで見つけ、
修正の前のビルドの自己完結型 E2E で挙動を確かめた）**

## 事象

- ルートの action に書いた上流の TLS（`tls_ca`・`tls_client_cert`・`tls_client_key`。F-217）を組み立てるとき、`build_backend` は
  kTLS の有効・無効を `CURRENT_CONFIG.load().ktls_config.enabled` から読む（`src/config/loaded.rs` の `build_backend`。
  `upstream_tls::intern(t, CURRENT_CONFIG.load().ktls_config.enabled)`）。
- `CURRENT_CONFIG` は、起動時にはまだ既定値（kTLS 無効）で、リロードのときは**前の**設定を指す。`[upstreams.<名前>]` に書いた同じキーは、
  読み込み中の設定の値を使う（`intern(..)` に読み込み中の値を渡す）。書く場所で扱いが違う。
- そのため（推測。動かしていない）: `[tls] ktls_enabled = true` でも、ルートに書いた mTLS の上流は起動時には kTLS 無しで組み立てられ、
  kTLS の設定を変えてリロードすると 1 回遅れて反映される。

## 確かめたこと（2026-12-06）

- 推測より悪かった。`[tls] ktls_enabled = true` の veil では、ルートに書いた mTLS の上流への要求が**全部 502** になる。起動時の
  `CURRENT_CONFIG` は既定値（kTLS 無効）なので、ルートの mTLS の rustls の設定は鍵の取り出し（`enable_secret_extraction`）を許さずに
  作られる。一方、接続の時のコネクタ（`src/config/tls_connector.rs` の `tls_connector`・`tls_connector_h2` の `TlsProfile::Custom`）は
  動いている設定の `ktls_config.enabled`（true）で kTLS を試み、ULP を付けた後の鍵の取り出しの失敗は致命的（`KtlsEnableResult::Fatal`）
  なので、`ktls_fallback_enabled` に関わらず接続は失敗する。ログは
  `kTLS fatal error: Failed to extract secrets: General("Secret extraction is disabled"), connection cannot continue`。
  - 修正の前の `build_backend` に戻した一時的なビルドで、下の自己完結型 E2E `b520_route_mtls_upstream_over_ktls` が 502 とこのログで
    失敗することを確かめた（2026-12-06、`--features full`）。
- `[upstreams.<名前>]` に書いた同じキーは読み込み中の値を使うので、起動では起きない。ただし kTLS の設定はリロードで変わらない
  （`reload_config` は起動時の `ktls_config` を持ち続け、コネクタはその値で kTLS を試みる）ので、ファイルの `ktls_enabled` を
  true から false へ変えてリロードすると、`[upstreams]` の mTLS は鍵を渡せない設定で作り直され、その上流への要求が全部 502 になる
  （起票時の改修案のとおりルートも読み込み中の値にすると、ルートも同じになる）。下の E2E で、ルートを直した上で `[upstreams]` だけ
  読み込み中の値に戻したビルドが、リロードの後の `/up` の 502 で失敗することを確かめた。

## 修正

- `build_backend`・`build_backend_loaded` が `ktls` を引数で受け、ルートの mTLS の `intern` に渡す（`src/config/loaded.rs`）。
  `resolve_routes` は、上流への接続のコネクタが使う値に合わせて、起動と `veil -t` では読み込み中の設定の `[tls] ktls_enabled`、
  リロードでは動いている設定（`CURRENT_CONFIG`）の値を、ルートと `[upstreams]` の両方に渡す（起票時の改修案の「読み込み中の値」から
  変えた。理由は上の「確かめたこと」）。
- NetBSD の chroot の後の解決し直し（`reresolve_routes_after_chroot`）は File のルートだけを組み立て直す（File のルートは kTLS の値を
  使わない）。ほかのルートは chroot の前に組み立てたものを使い続けるので、ルートの mTLS のファイルを chroot の中で読み直さない
  （`[upstreams]` の mTLS と同じ。B-516 で解決し直しの失敗を起動の停止にしたので、chroot の中に mTLS のファイルが無い構成が
  起動しなくなるのを避ける）。

- 文書: `running.md`（英日）のホットリロードの表に、kTLS の設定（`ktls_enabled`・`ktls_fallback_enabled`・`tcp_cork_enabled`）は
  再起動が要ることを足した（今までも同じ動きで、書いていなかった）。

## 確認

- 単体 `config::loaded::b520_route_mtls_ktls_tests::upstream_mtls_uses_the_ktls_setting_the_connector_uses`: 今の設定（`CURRENT_CONFIG`）と
  違う値と同じ値の `ktls_enabled` を読み込み、ルートの mTLS と `[upstreams.mesh]` の rustls の設定の `enable_secret_extraction` が、起動
  （`load_config`）では読み込んだ値、リロード（`load_config_without_tls`）では動いている値になる。修正の前は起動の
  `left: (false, true)` で失敗した。
- 単体 `reresolve_after_chroot_keeps_route_mtls_built_before`: chroot の後の解決し直しが、CA のファイルを消したルートの mTLS を組み立て直さず
  （誤りにならず）、同じ TLS の設定を使い続ける。File のルートの判定を外すと失敗する。
- 自己完結型 E2E `b520_route_mtls_upstream_over_ktls`（Linux・`ktls` feature。カーネルの tls ULP が無ければ飛ばす）: 平文で受ける veil
  （`ktls_enabled = true`・`ktls_fallback_enabled = false`）が、ルートに書いた mTLS（`tls_client_cert`・`tls_client_key`・`tls_ca`・
  `expected_san`）と `[upstreams.mesh]` に書いた mTLS で、mTLS 必須の上流へ中継して 200。ファイルの `ktls_enabled` を false に変えて
  SIGHUP した後も 200（`--features full` と `full,epoll` で成功）。
- `./tests/e2e_setup.sh test ktls`（プロキシの kTLS を有効にした E2E。2026-12-06、597 件成功）。この設定にはルートの mTLS が無いので、
  上流の kTLS の経路の回帰として回した（ルートの mTLS と kTLS の組み合わせは上の自己完結型 E2E で見る）。

## 改修案（起票時）

- `build_backend` に読み込み中の設定の kTLS の値を渡す（`[upstreams]` と同じ）。B-516 でルートの組み立てを読み込みの 1 か所に
  まとめた後に直す。
- 試験: 単体で、`ktls_enabled = true` の設定を読み込むと、ルートの mTLS の `intern` に true が渡ること（起動時とリロード）。
  上流の kTLS の E2E（`./tests/e2e_setup.sh test ktls`。CI の外）で、ルートの mTLS の上流が動くこと。

## 関連

- [B-516](B-516-route-backend-build-failure-falls-through.md)・F-217（ルート・upstream の上流の mTLS）・B-259（上流の kTLS の E2E）
