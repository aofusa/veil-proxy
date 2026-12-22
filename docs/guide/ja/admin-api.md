# 管理 API・キャッシュ Purge API

[← ドキュメント目次](README.md) · [English](../admin-api.md)

## Admin API

Admin APIは設定可能なプレフィックス（デフォルト: `/__admin`）配下でランタイム管理エンドポイントを提供します。すべてのエンドポイントでIP制限とBearerトークン認証が必要です（設定方法は[キャッシュPurge管理API](#キャッシュpurge管理api)を参照）。

エンドポイントと `PURGE` メソッドは HTTP/1.1・HTTP/2（TLS・h2c）・HTTP/3 で同じに、ルートの照合の前に応えます（管理の要求は上流へ届きません）。プレフィックスの下でも、下の表に無いパスは普通にルートへ進みます。

### エンドポイント一覧

| メソッド | パス | 説明 |
|---------|------|------|
| `GET` | `/__admin/config` | 現在の設定をJSONダンプ（secretはマスク） |
| `GET` | `/__admin/stats` | ランタイム統計（`{"uptime_secs":N}`: 起動からの秒数） |
| `GET` | `/__admin/vds` | VDS クライアントの状態: 接続・制御プレーン・適用中の版・最後の NACK の理由・回数・配信された実行時の値のうち効いているものとローカルの上書きに隠れたもの（VDS 無効時は `{"enabled":false}`） |
| `POST` | `/__admin/reload` | 設定ホットリロードをトリガー |
| `POST` | `/__admin/tls/reload` | 証明書と秘密鍵のファイルを読み直す（`[tls]` を設定していれば `auto_reload` の値にかかわらず動作。TLS を設定していないと `409`） |
| `POST` | `/__admin/cache/purge` | キャッシュPurge（詳細は下記参照） |
| `PURGE` | 任意のパス | パスに一致するキャッシュエントリを削除 |

### 使用例

```bash
# 現在の設定を取得（secretはマスク済み）
curl -H "Authorization: Bearer changeme" https://proxy.example.com/__admin/config

# ランタイム統計を取得
curl -H "Authorization: Bearer changeme" https://proxy.example.com/__admin/stats
# → {"uptime_secs": 3600}

# 設定リロードをトリガー
curl -X POST -H "Authorization: Bearer changeme" https://proxy.example.com/__admin/reload
# → {"ok":true}

# TLS証明書リロードをトリガー
curl -X POST -H "Authorization: Bearer changeme" https://proxy.example.com/__admin/tls/reload
# → {"ok":true}
# TLS を設定していないときは、読み直す証明書がありません:
# → 409 {"error":"certificate reload is not available (TLS is not configured, or the reload thread is not running)"}
```

`POST /__admin/tls/reload` の `200` は要求を受け付けたことを表します。リロード自体は非同期に動くので、結果はログ（`TLS certificate reloaded` または `TLS certificate reload failed, keeping the loaded certificate: ...`）で確かめてください。TLS を設定していないときや、リロードのスレッドが動いていないときは `409` を返します。

## キャッシュPurge管理API

プロキシを再起動せずにキャッシュエントリを無効化します。

> **必要なフィーチャー**: `--features cache` および config の `[admin]` セクション

### 設定

```toml
[admin]
enabled = true
path_prefix = "/__admin"    # 管理エンドポイントのプレフィックス
secret = "changeme"         # 認証用Bearerトークン
# allowed_ips = ["127.0.0.1", "::1", "10.0.0.0/8"]  # IPアドレス許可リスト（空の場合は loopback だけ）
```

### Purge操作

すべてのPurgeリクエストに `Authorization: Bearer <secret>` ヘッダーが必要です。

| メソッド | パス | クエリ | 効果 |
|---------|------|--------|------|
| `PURGE` | 任意のパス | — | パスに一致するキャッシュエントリを削除 |
| `POST` | `/__admin/cache/purge` | `key=/path` | 正確なキーで削除 |
| `POST` | `/__admin/cache/purge` | `prefix=/api/` | プレフィックスで一括削除 |
| `POST` | `/__admin/cache/purge` | `pattern=/static/*.css` | globパターンで削除 |
| `POST` | `/__admin/cache/purge` | `all=true` | キャッシュ全削除 |

**レスポンス**: `{"purged": N}`（Nは削除されたエントリ数）

### 使用例

```bash
# 特定ページのキャッシュを削除
curl -X PURGE "https://proxy.example.com/blog/post-1" \
  -H "Authorization: Bearer changeme"

# API全体のキャッシュを削除
curl -X POST "https://proxy.example.com/__admin/cache/purge?prefix=/api/" \
  -H "Authorization: Bearer changeme"

# CSSファイルをglobパターンで削除
curl -X POST "https://proxy.example.com/__admin/cache/purge?pattern=/static/*.css" \
  -H "Authorization: Bearer changeme"

# キャッシュ全削除
curl -X POST "https://proxy.example.com/__admin/cache/purge?all=true" \
  -H "Authorization: Bearer changeme"
```

### アクセス制御

| 条件 | レスポンス |
|------|-----------|
| 送信元IPが `allowed_ips` に含まれない | `403 Forbidden` |
| `Authorization` ヘッダーなし | `401 Unauthorized` |
| 誤ったシークレット | `401 Unauthorized` |
| 管理API無効 | `404 Not Found` |
| 成功 | `200 OK`、`{"purged": N}` |

IP制限は認証より先にチェックされます。`allowed_ips` が空（デフォルト）の場合は loopback（と UDS のリスナー）だけを許可します。すべてを許可するには `["0.0.0.0/0", "::/0"]` と書きます。項目の読み方は [`[prometheus] allowed_ips`](observability.md#アクセス制御) と同じで、読めない項目は設定の誤りになり、二重スタックのリスナーの IPv4 のクライアントには IPv4 の項目が当たります。

秘密は定数時間で比べます。1 つの IP から 1 分間に 10 回認証に失敗すると、そのレートが下がるまでその IP は正しい秘密でも
`401 Unauthorized` になります。
IPv6 のクライアントは /64 ごとに数え（1 つの /64 の中でアドレスを替えても回数は戻りません）、IPv4 射影のアドレスは
その IPv4 のアドレスとして数えます。秘密は長い乱数にしてください（上限は推測を遅くするだけで、多数のネットワークを
使える相手は止められません）。

| 形式 | 例 |
|------|-----|
| 単一IPv4 | `127.0.0.1` |
| IPv4 CIDR | `10.0.0.0/8` |
| 単一IPv6 | `::1` |
| IPv6 CIDR | `fe80::/10` |
