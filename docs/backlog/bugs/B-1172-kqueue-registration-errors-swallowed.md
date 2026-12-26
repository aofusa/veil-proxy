# B-1172: kqueue の reactor が、登録の失敗も読み飛ばす

**状態: 未着手（2026-12-26 起票）**。優先度 P3（バグ）。

- 場所・領域: ランタイム

## 事実

（B-1167 の読むだけの調べが見つけた。コードの読み）kqueue の reactor が、変更の適用の失敗（`EV_ERROR` の付いた kevent）を全部読み飛ばす（`src/runtime/reactor/executor.rs` の `EV_ERROR` の `continue`）。閉じた fd への `EV_DELETE` の ENOENT・EBADF は読み飛ばしてよいが、登録（`EV_ADD`）の失敗も捨てるので、その fd を待つタスクは起こされず、ログも出ない = 資源の不足などで登録が失敗すると、その接続が止まり続ける。直し方の案 = `EV_DELETE` の ENOENT・EBADF は今のまま、それ以外は、その fd の待ちを起こして（I/O のやり直しで本当の誤りが出る）、間引いた warn を出す
