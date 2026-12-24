# B-1014: Proxy-Wasm: 空の値をゲストへ渡すと Go の SDK のフィルタが失敗する

**状態: 完了（2026-12-24）**。優先度 P2（安全に関わる・前から在る = 公開済みの版にも在る。Go の SDK のフィルタだけ）。

- 場所・領域: Wasm

## 事実

Proxy-Wasm: ホストが**空の値**をゲストへ渡す時、ゲストの確保関数（`proxy_on_memory_allocate`）を**大きさ 0** で呼ぶ（`src/wasm/host/headers.rs:553` の `proxy_get_header_map_value`・`properties.rs:551`・`shared_data.rs:59` など）。Go の SDK の確保関数は `buf := make([]byte, size); return &buf[0]` なので、大きさ 0 で panic → ホスト関数がトラップ → その要求でフィルタが失敗する。**遠くのクライアントが、フィルタが名前で読むヘッダを空の値で送るだけで起こせる**（`fail_closed` なら 503・`fail_open` なら**そのフィルタを飛ばせる**）。クエリの無い要求で `request.query` を読む時も同じ。Envoy（cpp-host の `copyToPointerSize`）は、空なら確保関数を呼ばず、ポインタ 0・長さ 0 を書く（`src/wasm/host/shared_queue.rs:291` は既にこの形）。**直し = 値を確保して渡す全部のホスト関数を、Envoy と同じ形にする**（空なら呼ばない・0 と 0 を書く・OK）。利用者に見える変更 = Rust SDK の `get_property`・`get_buffer`・`get_shared_data` が、空の値を `Some(空)` でなく `None` で受け取る（Envoy と同じ。ヘッダの値は SDK の側が空の文字列にする見込み = 担当が SDK のコードで確かめる）→ リリースノートと F-339 の表へ。B-1008（`plugin_root_id` の既定が空）の副作用（Go のフィルタが `plugin_root_id` を読むとトラップ）もこれで消える。B-997 の独立の見直し（2026-12-24。コードの読み・未再現）→ **B-997 の 3 巡目で直す**

## 直し

- 公開済みの版にも在る。Go の SDK の確保関数は大きさ 0 で panic する。`proxy_get_header_map_value`・`proxy_get_property`・`proxy_get_shared_data` は、空の値では確保関数を呼ばず、番地 0・長さ 0・OK を返す。`proxy_get_status` は番地 0 も書く。
- Rust の SDK のフィルタは、空の `get_property`・`get_shared_data` が `Some(空)` でなく `None` になる。
- 確かめ: 単体 `b1014_`・E2E `b1014_`（Go の実物のモジュール）。
