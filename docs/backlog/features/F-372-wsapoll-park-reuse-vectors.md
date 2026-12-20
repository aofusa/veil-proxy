# F-372: WSAPoll の park で、待つソケットの一覧と `WSAPOLLFD` の配列を毎回確保しない

**状態: 未着手（2026-12-14。B-610 の見直しで分けた）**

**優先度: P3**

## 背景

- Windows の reactor（`veil_poller_wsapoll`）の park（`src/runtime/reactor/executor.rs` の `park`）は、呼ばれるたびに 2 つの
  `Vec` を確保して捨てる:
  1. `FD_TABLE` の `armed_entries()`（`src/runtime/reactor/poller.rs`）が、待っているソケットの `(fd, armed)` の一覧を新しい
     `Vec` に集めて返す。
  2. `WsaPoller::wait`（`src/runtime/reactor/wsapoll.rs`）が、その一覧から `WSAPOLLFD` の配列を新しい `Vec` に作る。
- WSAPoll はカーネルに待つ集合を覚えさせる API が無いので、一覧を毎回作ること（ソケットの数に比例する手間）は避けられない。
  確保と解放は避けられる（届いたイベントの `EVENT_BUF` は以前からスレッドローカルで使い回している）。
- B-610 で、`yield_now` が譲る前に待ち時間 0 の park を 1 回行うようになった（reactor の `poll_events_now`）。WSAPoll では
  譲るたびにこの 2 つの確保が走る（epoll・kqueue は確保しない）。

## やること

- 2 つの `Vec` をスレッドローカル（`EVENT_BUF` と同じ形の `RefCell<Vec<_>>`）に置き、`clear` して使い回す。
  - `armed_entries()` を、渡された `Vec` を埋める形（例 `fill_armed_entries(&self, out: &mut Vec<(RawFd, u32)>)`）にする。
  - `WsaPoller::wait` の `WSAPOLLFD` の配列も、使い回す `Vec`（ポーラーのフィールドか、スレッドローカル）にする。
- 一覧が大きく伸びた後で容量を持ち続けないよう、待つソケットの数に対して容量が大きすぎたら縮める（`EVENT_BUF` は固定の容量
  なので、同じ形にはならない。縮める閾値を決める）。
- WSAPoll 以外のバックエンドのコードは変えない（`cfg(veil_poller_wsapoll)` の中だけ）。

## 確かめること

- Windows の単体試験（`runtime::`）と自己完結型 E2E（Windows で回るもの。aofish の Windows か GitHub の Windows のランナー）。
- 確保の回数: park あたり 2 回が 0 回になること（`alloc-stats` の feature の数え上げか、試験のビルドだけの数え上げ）。
- 要求あたりの時間か命令: Windows で同じバイナリの交互の比べ（`tools/perf/` の Windows の手順。ソケットの数を増やした形も）。

## 関連

- [B-610](../bugs/B-610-uring-executor-does-not-reap-completions-while-a-task-keeps-waking-itself.md)（譲るたびの待ち時間 0 の
  park）・B-88（WSAPoll はローカルの `shutdown` を通知しない）・F-120（reactor のバックエンド）
