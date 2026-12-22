# B-822: `[prometheus]`・`[admin]` の `allowed_ips` は検査が無く、読めない項目を黙って許可せず、IPv4 射影の接続元にも当たらない

**状態: 直した（2026-12-22。fix/v0120-b822-metrics-admin-allowed-ips）**。優先度 P3。

## 内容

- 所と事象: `[prometheus] allowed_ips`・`[admin] allowed_ips` は検査が無く、読めない項目（前後の空白つきを含む）を
  黙って許可しない（`src/config/prometheus.rs` の 2 つの `is_ip_allowed`。閉じる側なので守りは外れない）。接続元を
  `to_canonical` しないので、二重スタックのリスナーでは IPv4 の項目が射影の接続元（`::ffff:a.b.c.d`）に当たらない。
  要求ごとに文字列を解析している。自前の読み方なので、今回の厳しい文法は掛からない。直すなら読み込みで
  `parse_ip_list` に通して `CidrRange` を持つ（通っていた設定が断られ得るので親の判断が要る）。
- 見つけた経緯: 2026-12-22、[B-781](B-781-blocked-ips-entry-with-spaces-validated-but-ignored.md) の担当の点検。コードの読み。

## 直し（2026-12-22）

- `validate_config` が `[prometheus]`・`[admin]` の `allowed_ips` を `parse_ip_list` に通す（無効の節でも）。起動・リロード・
  VDS の適用・`veil -t` が読めない項目を断る。文は `[表] allowed_ips: ... at entry N`（値は写さない）。
- 型 `AllowedIps`（`src/config/net_policy.rs`）: 書いた項目と、B-780 の `BlockedIps` の範囲の並びを読み込みで持つ。
  `BlockedIps::contains` が接続元を `to_canonical` する。要求ごとの項目の解析と自前の CIDR の照合は消した。
- 空の一覧の意味は変えない（loopback と UDS のリスナーだけ。B-231）。
- 二重スタックのリスナーでの副作用: `/96` より短い IPv6 の項目（`::/0`・`::/80` など）は、IPv4 のクライアント（射影の接続元）に
  当たらなくなった（以前は当たった）。B-781 と同じ読み方。全許可の `["0.0.0.0/0", "::/0"]` は変わらない。

## 確かめ

- 足した単体 2 件（`full` で 20 回: 51115357064）・`config::` の単体（`full` 51117558467、Windows 51117994396）。
- E2E 2 件を 5 回（`full` 51117063621、`full,epoll` 51115364929）。
- clippy: `full`（51115348437）・`full,epoll`（51117077726）・feature なし（51117093842）・1.96.0（51117571442）。
- 変異（`to_canonical` と検査を外す。`probe/b822-mut`）: 単体 2 件が赤（51116727928）、E2E 2 件が赤（51116738610。
  `127.0.0.1` の一覧でメトリクスが 403・`veil -t` が成功してしまう）。

## 確かめていないこと

macOS・BSD、二重スタックの E2E の Linux 以外（試験は Linux だけ）、VDS の適用（同じ `validate_config` を通る。コードの読み）、
性能（測っていない。データプレーンの通常の要求の経路は変えていない）。

