# B-840: 管理 API の `/config` の応答は、`path_prefix`・`path`・`allowed_ips` の文字列を JSON の escape 無しで連結する

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P4。

## 内容

- 事象: `GET <admin>/config` の応答は `path_prefix`・`path`・`allowed_ips` の文字列を JSON の escape 無しで連結する。`"` や制御文字を含むと
  壊れた JSON になる。`allowed_ips` は B-822 の検査で、前後の空白（改行を含む）以外は入らなくなった。
- 場所: `src/proxy/mod.rs` の `build_admin_config_json`。
- 見つけた経緯: 2026-12-22、[B-822](B-822-metrics-and-admin-allowed-ips-unvalidated.md) の担当の報告。
