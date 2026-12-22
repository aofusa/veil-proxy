# B-815: kTLS で受信する上流の HTTP/2 の接続も、NewSessionTicket だけを受けると、次の平文まで新しい要求を書かない

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P3。

## 内容

- 所: `src/ktls_rustls.rs` の `KtlsClientStream::read_plaintext`（`EIO` の後の `ControlRecord::Skipped` の腕）。
- 筋書き: 上流が NewSessionTicket だけを送る → `read` が `EIO` → `consume_control_record` が取り出して `Skipped` → `continue` で
  読み直し、次の平文まで読み取りの中で待つ → その間、新しい要求の HEADERS もアイドルの期限も進まない（B-769 と同じ形）。
- コードの読みだけ（見直しも同じ読み）。kTLS は既定で切。握手の直後のチケットは、SETTINGS が続けば止まりが解ける。
- 直す案: `Skipped` の腕で `WAIT` が偽なら `WouldBlock` を返す。`read` の生成物は変わらない見込み。待ちへ直接戻る条件
  （`reads_may_complete_inline`）は kTLS で偽なので、ループの 1 周を通って待ちへ戻る（それで足りる）。
- 試験には、カーネルの TLS が使える機械か、`EIO` を返す代わりの接続が要る。
- 起票のときの要約（B-769 の担当と見直しの読み: `read_plaintext` の `Skipped` の腕が `continue` で次の平文を中で待つ。
  直す時は `Skipped` の腕に `if !WAIT { WouldBlock を返す }` で、`read` の生成物は変わらない見込み。kTLS は既定で切・チケットの直後に
  SETTINGS が続くのが普通なので P3）。
