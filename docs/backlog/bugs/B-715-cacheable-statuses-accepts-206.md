# B-715: `cacheable_statuses` に 206 を書けて、部分の応答を全体のエントリとして保存する

**状態: 修正済み（2026-12-21、F-355 の第 1 段と一緒。F-355 の設計が番号を取った）**

## 事象

`[route.cache] cacheable_statuses` は 206（Partial Content）を拒まなかった。206 を並べると、Range の要求への 206 の本文
（要求した範囲だけ）を、そのキーの全体のエントリとして保存し、Range の無い要求にも一部の本文を返した。

## 修正

設定の検査（`config::validate` の `validate_route_config`。起動・リロード・`veil -t`・ライブラリの起動前の検査が同じ関数を
通る）で、206 を含む `cacheable_statuses` を誤りにする:

```
route[N]: [route.cache] cacheable_statuses contains 206; partial responses cannot be cached (a 206 holds only the requested range, and a cached entry is also served to requests without Range)
```

206 を並べていた設定は、これから読み込めない（起動しない・リロードは前の設定のまま）。F-339 の表に書いた。

## 試験

- `config::validate` の `b715_tests::cacheable_statuses_reject_206`: `[200, 206]` は上の文（全体を比べる）で断り、206 の
  無い並び（既定の `[200, 301, 302, 304]` など）は通る。

## 関連

- [F-355](../features/F-355-proxy-cache-disk-tier.md)（検討の 1.4 の 3）
