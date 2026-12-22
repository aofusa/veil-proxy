# B-825: 上流の HTTP/2 で、1xx + END_STREAM を断らず、受け終えたストリームへのあふれる WINDOW_UPDATE で完結した応答が誤りになる

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P3。

## 内容

- 見つけた経緯: 2026-12-22、[B-790](B-790-h2-upstream-does-not-enforce-receive-window.md) の担当と独立の見直し。どちらも前からある。
- **上流の 1xx の応答に付いた END_STREAM を見ない**（P3 の案。見直しが見つけた、前からある問題。`on_headers`）。1xx の腕が END_STREAM を
  見ずに戻るので、103 + END_STREAM の後の DATA・HEADERS を受け入れる。案: 1xx + END_STREAM は PROTOCOL_ERROR で断る（RFC 9113 §8.1）。
- **応答を受け終えたストリームへの、あふれる WINDOW_UPDATE が、完結した応答を誤りにする**（P3 の案。見直しが見つけた、前からある問題。
  `handle_frame` の WINDOW_UPDATE）。END_STREAM まで受けていても `Reset` を積む。起きるのは違反した上流だけ。案: `ST_REMOTE_CLOSED` なら
  `Reset` を積まない。
