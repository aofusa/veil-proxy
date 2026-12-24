# B-1017: OpenBSD で試験の台のブロッキングの `connect` が戻らないことがある

**状態: 未着手（2026-12-24 起票）**。優先度 P3（試験・OpenBSD 7.9 で 1 回。製品の経路に同じ形が在れば P2 に上げる）。

- 場所・領域: ランタイム・OS

## 事実

試験の台のブロッキングの `connect` が、OpenBSD で戻らない事が在る: lib の `runtime::reactor::executor::tests::b862::b862_self_waking_task_does_not_add_event_polls` が、`pair()`（`src/runtime/reactor/executor.rs:1751`。`TcpListener::bind` → `std::net::TcpStream::connect` → `accept`）の connect(2) の中（wchan `netcon`）で止まった。**ソケットは両端とも ESTABLISHED**（`netstat`・`fstat`）= 握手は終わっているのに connect が戻らない（カーネルの起こし忘れに見える = 推測）。親が `join` で待つので、試験の期限（ゲストの台本では 50 分）まで止まる。記録 = `other-os/round5/openbsd/ob20-libx2-hang.md`（egdb のスタックつき）。直し: (1) 試験の台の connect を、期限つきの共通の関数（`connect_timeout` = 非ブロッキング + poll の道。1 回やり直す）へ = lib と `tests/` の `pair()` の類を全部引く。(2) **製品の経路**（`#[cfg(test)]` の外）に、期限なしのブロッキングの `std::net::TcpStream::connect` が残っていないかを引く（offload のスレッドで使っていれば、この形で 1 本ずつ失う）= 在れば期限つきにして P2。上流（OpenBSD）への報告は人の判断。2026-12-24 の g22b（p24c）
