# B-620: ACME の E2E（Pebble）が、ランナーの DNS が `*.localhost` を解決しないと落ちる

**状態: 修正済み（2026-12-09、integ/v0120-wave8b。nightly の `privileged e2e (io_uring)` が 1 回落ちて見つけた）**

## 事象

- 2026-12-09 の nightly（run 48252182797、コミット 607b8c6f、ジョブ `privileged e2e (io_uring)` の
  `ACME with a privilege drop (Pebble)`）が `FAIL: certificate not issued by Pebble` で落ちた。
- veil のログ: `[ACME] issuance failed … authorization for "veil.localhost" became Some("invalid")`、Pebble の理由は
  `lookup veil.localhost on 168.63.129.16:53: no such host`（HTTP-01 の検証の先の名前を引けない）。
- 同じ日の別のコミット（e8a8975a）の同じジョブは通っている。そのコミットの変更（HTTP/3 のアクセスログ）は ACME に触れていない。

## 原因

- `tests/acme/pebble_e2e.sh` は Pebble をホストのネットワークのコンテナで動かし、検証の先を `veil.localhost:5002` にする。
  `*.localhost` をループバックへ解決するのは systemd-resolved のスタブ（127.0.0.53）で、普通の DNS は答えない。
- コンテナの `/etc/resolv.conf` がスタブを指すか、上流の DNS（GitHub のランナーでは 168.63.129.16）を直接指すかは、
  ランナーのイメージと Docker の版で変わる。上流を指した回だけ、Pebble（Go の解決器）が名前を引けずに検証が失敗する。
- 試験の仕掛けの問題で、veil の動きは正しい（HTTP-01 の待ち受けは開いていて、発行を再試行している）。

## 修正

- Pebble のコンテナに `--add-host "$DOMAIN:127.0.0.1"` を渡し、コンテナの `/etc/hosts` に名前を書く（環境の DNS に頼らない）。

## 確認

- 修正後のコミットで nightly の同じジョブが通ること（GitHub のランナー）。手元の Docker では動かしていない。

## 関連

- B-507（特権の降格と ACME）・F-05（ACME）・`tests/acme/pebble_e2e.sh`
