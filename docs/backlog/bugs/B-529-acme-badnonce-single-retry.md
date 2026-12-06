# B-529: ACME の badNonce の再試行が 1 回だけで、Pebble の意図的な拒否が 2 回続くと発行が 1 回失敗する

**状態: 修正済み（2026-12-06、fix/v0120-startup-config）**

## 事象

夜間のジョブ "privileged e2e (epoll)" の手順 "ACME with a privilege drop (Pebble)" が 1 回落ちた（run 47606737453 の初回。再実行は成功）。
`tests/acme/pebble_e2e.sh` が `FAIL: an issuance attempt failed` を出した。`veil.log` に
`[ACME] issuance failed (retry in 5s): ACME https://localhost:14000/authZ/... returned 400: {`（発行スレッドの開始から 11 ms 後）があり、
5 秒後の再試行で証明書は発行された。400 の JSON 本文は CI のログに無い（スクリプトが `grep "ACME"` の行だけを出し、本文は次の行に続くため）。

## 原因

- 確認したこと: `src/acme/client.rs` の `post()` は badNonce を 1 回だけ再試行する（`for attempt in 0..2`、再試行は `attempt == 0` のときだけ）。
  2 回続けて拒否されると `ACME <url> returned 400: ...` になり、発行の試行全体が失敗して 5 秒後にやり直す。
- 推測のまま（CI のログに本文が無いので 400 の種類は確かめていない）: Pebble は有効な nonce も一定の割合
  （`PEBBLE_WFE_NONCEREJECT`、既定 5%）で badNonce として拒否する。2 回続く確率は POST 1 回あたり 0.25%、1 回の発行は POST が約 10 本なので、
  発行の 2〜3% が初回で失敗する計算になる。落ちた 1 回はこれと整合するが、同一とは確認していない。
- 本番の CA は古い nonce のときだけ拒否するので、通常は 1 回の再試行で足りる。RFC 8555 6.5 節はクライアントが再試行すべきとしている。

## 修正

- `post()` の badNonce の再試行を 3 回に増やした（合わせて 4 回送る。定数 `BAD_NONCE_RETRIES`）。毎回、拒否した応答の nonce を使い、待たない。
  全部拒否されたら `ACME <url>: the server rejected the nonce 4 times (badNonce)` を返す（末尾の到達しない `Err` は `unreachable!` に）。
  制御プレーンの専用スレッドの処理で、データプレーンではない。
- 単体試験（`src/acme/client.rs`）: 平文 http の `TcpListener` スレッドで最小の ACME サーバを立てる（`check_url` は、ディレクトリが http なら
  http の URL を許すので、本体に継ぎ目を足さずに済む）。(a) badNonce 3 回の後に 200 で 4 回送って成功し、毎回前の応答の nonce を使う、
  (b) 常に badNonce なら 4 回送って新しいエラー、(c) 別の種類の 400 は再試行せずに返す。
- `tests/acme/pebble_e2e.sh`: `veil.log` を出す FAIL の経路は全部 `veil.log` の全体を出す（`tail -40`・`grep ACME` をやめた）。
  `issuance failed` の検査は弱めていない（権限降格の後に発行スレッドが初回で保存先へ書けることを示す検査）。Pebble の起動は変えていない
  （5% の拒否は残り、再試行の経路を通す）。

## 確認

- `cargo test --lib --features full acme::client`: 4 件成功（新規 3 件）。`cargo test --lib --features full` 全体 1577 件成功。fmt・clippy（full、full,epoll、`-D warnings`）・`cargo check --no-default-features`・`check-messages.py` は問題なし。
- `tests/acme/pebble_e2e.sh` は Docker が要るので走らせていない（`bash -n` の構文検査だけ）。

## 残り

- Pebble の E2E の実行（CI の夜間ジョブ）での確認。
