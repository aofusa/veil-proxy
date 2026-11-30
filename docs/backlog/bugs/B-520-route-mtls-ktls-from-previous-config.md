# B-520: ルートに書いた上流の mTLS は、kTLS の設定を読み込み中の設定ではなく `CURRENT_CONFIG`（前の設定）から読む

**状態: 未着手（2026-11-30 起票。[B-516](B-516-route-backend-build-failure-falls-through.md) の計画でコードを読んで見つけた。挙動は未確認）**

## 事象

- ルートの action に書いた上流の TLS（`tls_ca`・`tls_client_cert`・`tls_client_key`。F-217）を組み立てるとき、`build_backend` は
  kTLS の有効・無効を `CURRENT_CONFIG.load().ktls_config.enabled` から読む（`src/config/loaded.rs` の `build_backend`。
  `upstream_tls::intern(t, CURRENT_CONFIG.load().ktls_config.enabled)`）。
- `CURRENT_CONFIG` は、起動時にはまだ既定値（kTLS 無効）で、リロードのときは**前の**設定を指す。`[upstreams.<名前>]` に書いた同じキーは、
  読み込み中の設定の値を使う（`intern(..)` に読み込み中の値を渡す）。書く場所で扱いが違う。
- そのため（推測。動かしていない）: `[tls] ktls_enabled = true` でも、ルートに書いた mTLS の上流は起動時には kTLS 無しで組み立てられ、
  kTLS の設定を変えてリロードすると 1 回遅れて反映される。

## 改修案

- `build_backend` に読み込み中の設定の kTLS の値を渡す（`[upstreams]` と同じ）。B-516 でルートの組み立てを読み込みの 1 か所に
  まとめた後に直す。
- 試験: 単体で、`ktls_enabled = true` の設定を読み込むと、ルートの mTLS の `intern` に true が渡ること（起動時とリロード）。
  上流の kTLS の E2E（`./tests/e2e_setup.sh test ktls`。CI の外）で、ルートの mTLS の上流が動くこと。

## 関連

- [B-516](B-516-route-backend-build-failure-falls-through.md)・F-217（ルート・upstream の上流の mTLS）・B-259（上流の kTLS の E2E）
