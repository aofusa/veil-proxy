# B-791: 上流の HTTP/2 で、END_STREAM の後に届いた DATA を本文に足す

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P3。

## 見つけた所

B-771 の担当が見つけた別の問題（2026-12-22。コードの読みだけ）。`upstream_mux.rs` の `handle_frame` の DATA（B-790 と同じ所）。

## 内容

見ているのは `st.reset` だけで `remote_closed` を見ない。列に残りがある間だけ。RFC 9113 §5.1 は STREAM_CLOSED。

## 案

B-790 と同じ所なので一緒に直す。
