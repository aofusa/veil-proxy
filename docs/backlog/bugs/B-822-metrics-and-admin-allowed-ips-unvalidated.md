# B-822: `[prometheus]`・`[admin]` の `allowed_ips` は検査が無く、読めない項目を黙って許可せず、IPv4 射影の接続元にも当たらない

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P3。

## 内容

- 所と事象: `[prometheus] allowed_ips`・`[admin] allowed_ips` は検査が無く、読めない項目（前後の空白つきを含む）を
  黙って許可しない（`src/config/prometheus.rs` の 2 つの `is_ip_allowed`。閉じる側なので守りは外れない）。接続元を
  `to_canonical` しないので、二重スタックのリスナーでは IPv4 の項目が射影の接続元（`::ffff:a.b.c.d`）に当たらない。
  要求ごとに文字列を解析している。自前の読み方なので、今回の厳しい文法は掛からない。直すなら読み込みで
  `parse_ip_list` に通して `CidrRange` を持つ（通っていた設定が断られ得るので親の判断が要る）。
- 見つけた経緯: 2026-12-22、[B-781](B-781-blocked-ips-entry-with-spaces-validated-but-ignored.md) の担当の点検。コードの読み。
