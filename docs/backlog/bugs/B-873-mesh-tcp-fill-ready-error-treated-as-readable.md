# B-873: メッシュの TCP の中継（`src/mesh/tcp.rs` の `fill_ready` の `unwrap_or(true)`）: rustls の誤りの後に `pump` の `read` へ進み、ソケットが空なら `readable().await` で待つ = 誤りになるレコードを送って黙る相手が、反対方向と無通信の期限（`idle_timeout`）を止めたまま接続を保てる疑い（コードの読みだけ。06213adb より前から同じ形）

**状態: 直した（2026-12-23）**。優先度 P2。

## 内容

- 見つけた所: B-865 の 2 巡目の見直し（opus。2026-12-23）。この直しの副作用ではない（06213adb にも同じ形）。コードの読みだけで、再現はまだ。
- 疑い: `src/mesh/tcp.rs` の `fill_ready`（枝の先頭で 89・105・107 行）は `fill_plaintext_nonblocking` の誤りを `unwrap_or(true)` で「読める」に倒す。
  rustls が誤り（壊れたレコード・`TooManyEmptyFragments` など）を返した後に `pump` の `read` へ進み、ソケットが空なら `readable().await` で待つ。
  誤りになるレコードを 1 つ送って黙る相手は、`relay` の輪をその側の待ちに留め、反対方向の中継と無通信の期限（`idle_timeout`）を止めたまま接続を保てる。
- やること: まず再現の試験（壊れたレコードを 1 つ書いて黙る相手 → 反対方向のデータが流れ続けるか・`idle_timeout` で閉じるか）。本当なら、誤りはその側の
  終わりとして扱う（`pump` へ進まずに閉じる）。
- 担当の型: opus（セキュリティの境界）。メッシュのレーン。B-869・F-399 と同じ関数なので束にできる。

## 再現の結果（2026-12-23。直す前の木）

疑いのとおり。`src/mesh/tcp.rs` の単体の試験 2 本（ユーザー空間の TLS）が、dev-check 51299417090（`full,mesh-istio,mesh-linkerd`）・
51299423061（同 `,epoll`）の両方で**赤**。`idle_timeout` は 3 秒。

- `b873_a_broken_downstream_record_does_not_hold_the_relay`: 下流が復号できないレコードを 1 つ送って黙る。12 秒たっても閉じず、始めから
  届いている上流の応答も下流へ 1 バイトも渡らない。
- `b873_a_broken_upstream_record_does_not_hold_the_relay`: 上流（`UpIo::Tls`）が同じことをする。12 秒たっても閉じない。

## 直し（2026-12-23）

`relay` の作り直し（B-869）の中で、`unwrap_or(true)` をやめた。TLS の誤り（rustls の誤り・kTLS の `EBADMSG`）は、その前に復号した平文を反対側へ
書き切ってから接続を終える（両側を閉じる）。誤りの後に可読を待たない。接続の誤り（RST など。OS の番号を持つもの）は今までどおり半クローズ。

試験: 再現の 2 本が緑。閉じる理由を無通信の期限と取り違えないように、この 2 本の `idle_timeout` を 3 秒から 24 秒（待つのは 12 秒）に変えた。足した
`b873_plaintext_before_a_broken_record_is_delivered` は、誤りの前の平文が上流へ届いてから閉じること。
変異（誤りを「読める」に戻す。51303715349）では、この 3 本が全部赤（12 秒たっても閉じない）。
