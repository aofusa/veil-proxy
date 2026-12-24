# B-1039: 試験の `free_port` の候補が FreeBSD のエフェメラルの範囲と重なる

**状態: 完了（2026-12-24。重複: B-821 へ併合）**。優先度 P3（試験の台）。

- 場所・領域: ツール・試験

## 事実

試験の `free_port()`（`tests/standalone/mod.rs`）の候補の範囲（20000 以上）が、FreeBSD ではエフェメラルの範囲の中に在り、選んでから veil が bind するまでの間に同じ番号が取られると起動に失敗する。FreeBSD の E2E `b724_b725_plugin_reply_fields_and_status_on_http1` が 1 回赤。B-821 と同じ事象なので併合した
