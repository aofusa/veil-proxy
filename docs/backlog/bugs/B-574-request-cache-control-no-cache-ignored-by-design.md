# B-574: 要求の `Cache-Control: no-cache`・`Pragma: no-cache` はキャッシュの引き当てに効かない（決めて、文書にする）

**状態: 修正済み（2026-12-07、fix/v0120-b494-cache-stores。B-494 の作業で見つけた。挙動は変えず、使われない関数を消して文書にした）**

## 事象

- `CachePolicy::request_bypasses_cache`（要求の `Cache-Control: no-cache`・`no-store`・`Pragma: no-cache` を見る）はデータプレーンの
  どこからも呼ばれず（単体試験だけ）、クライアントが `Cache-Control: no-cache` を付けてもキャッシュから返る。関数があるので
  効くように読める。

## 決めたこと

- リバースプロキシのキャッシュとして、**これが意図した挙動**。クライアントが上流への取得を強いられると、誰でも上流へ負荷を
  かけられる（キャッシュの意味が薄れる）。nginx（`proxy_cache`）・Varnish も既定では要求の `Cache-Control` を引き当てに使わない。
  RFC 9111 §5.2.1 は要求ディレクティブを共有キャッシュへの「要求」とし、キャッシュが従うことを必須にしていない。
- 要求の側からできることは無い。運用者が、パスをキャッシュに入れない（`bypass_patterns`）か、保存したエントリを消す
  （管理 API の purge）。

## 対応

- 使われない `CachePolicy::request_bypasses_cache` とその単体試験を消した（`src/` ・`crates/`・`tests/` に使う所は無い。確かめた）。
- `compression-cache.md`（英日）の注意事項に 1 行足した。

## 関連

- B-494（試験をマネージャーから `CachePolicy` へ移した所。ここで消した）
