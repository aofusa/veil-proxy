# B-1042: `b911` の早い応答の試験の時間の上限が足りない

**状態: 完了（2026-12-24）**。優先度 P2（試験の台。統合の門〈E2E の全部 `full,epoll`〉を時々赤にする = 確かめに要る道具）。

- 場所・領域: ツール・試験

## 事実

`tests/standalone/b911_tests.rs` の `b911_early_response_is_relayed_while_the_upload_is_jammed` の「h1 tls chunked -> https・jamlate」の行が、E2E の全部の実行で、時間の上限 `SOON`（Linux 5 秒）を少し超える（5.03〜5.28 秒）。経過の大半は、1 スレッドのクライアントが行ごとの 16 MiB の本文を作る待ちで、veil の側ではない。直し = `SOON` を全部の OS で 10 秒にした（試験だけ）
