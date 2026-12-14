# B-667: API のライブラリのクライアントは、プールの HTTP/1.1 の接続を生存確認せずに使う（上流が閉じた・書いた接続）

**状態: 未着手（2026-12-13。B-661 の修正で、ほかの TLS のクライアントのプールを見直して見つけた。コードの読み）**

## 事象

- `veil::api::client`（`src/api/client.rs`）の HTTP/1.1 のプール（`H1_POOL`）は、取り出すとき（`pool_take`）にアイドルの期限
  しか見ない。プロキシのプール（B-93 の `pool::pooled_conn_reusable`）と違い、`MSG_PEEK` の生存確認も、未読のデータの確かめも
  しない（平文・TLS とも）。
- そのため、プールにある間に上流がしたことが、次の要求に出る:
  - 上流がアイドルの接続を閉じた（FIN・TLS は close_notify と FIN）: 次の要求は書いた先で EOF を読んで失敗する。冪等な要求で、
    応答のバイトを 1 つも受けていなければ新しい接続で 1 回送り直す（`send_h1` の `pooled && nothing_received && idempotent`。
    F-177 と同じ規則）が、POST 等は `ErrorKind::Protocol`（`connection error: …`）を呼び出し側へ返す。
  - 上流がアイドルの接続に書いた（408 と `Connection: close`・`Content-Length` を超えたバイト）: 次の要求は `exchange` で要求を
    書いてから、待っていたその応答を自分の応答として読む（応答の取り違え。上流が後から返す本当の応答は読まない）。

## 影響

- API のライブラリのクライアント（Rust の `veil::api::client`・`veil-kit`・C の API の補助〈`crates/veil-capi-helpers`〉）で
  上流を呼ぶ利用者で、`pool_idle_timeout`（既定 60 秒）が上流のアイドルの期限より長い構成のとき、POST が失敗する・別の要求の
  応答を受ける。

## 案

- `pool_take` で、プロキシのプールと同じ判定を使う: `pool::pooled_conn_reusable(取り出した時刻, 期限, fd, 閉包)`。閉包は平文が
  `|| false`、TLS が `ClientTls::pooled_unread_reusable`（B-661。NewSessionTicket だけなら使い続け、close_notify・平文のデータなら
  捨てる）。アイドル 1ms 未満は確かめない（syscall を足さない）のも同じ。
- 試験: 単体（プールに置いた接続の上流が閉じた・408 を書いた・NewSessionTicket だけを送った）と、API のライブラリの E2E
  （`tests/api/`。上流がアイドルの接続を閉じた後の POST が成功する）。

## 関連

- [B-661](B-661-pooled-tls-upstream-with-unread-close-notify-or-stale-response-reused.md)（プロキシのプールの TLS の判定）・
  B-93（プールの生存確認）・F-177（冪等な要求の再送）・B-465（API のクライアントのプールの鍵の片付け）
