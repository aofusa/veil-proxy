# B-1279: HTTP/2: 上限で断った要求の DATA が届くと接続のエラーになる

**状態: 未着手（先に再現。B-894 と同じ所）（2026-12-28 起票）**。起票 2026-12-28。優先度 P2（バグ）。

- 場所・領域: HTTP/2

## 事実

（M28 の票の案。コードの読み・未再現）HTTP/2: 同時のストリームの上限で断った要求の本文（DATA）が続いて届くと、接続のエラー（PROTOCOL_ERROR）で、処理中のほかのストリームも切れる見込み（`src/http2/stream.rs` の `get_or_create_client_stream` が、断る時に `max_client_stream_id` を進めない → `validate_stream_not_idle` が idle と見なす）。SETTINGS を受ける前に上限を超える数の本文つきの要求をまとめて送るクライアントで起きる

## 仕分け

v0.12.0。
