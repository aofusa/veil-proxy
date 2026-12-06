# B-526: 壁時計が戻ると、HTTP/3 は戻る直前に出したセッションチケットで再開も 0-RTT もできない

**状態: 修正済み（2026-12-06、fix/v0120-startup-config。16 コアの WSL2 の検証機でだけ落ちる自己完結型 E2E〈`f314_…`〉を調べて見つけた）**

## 事象

- 自己完結型 E2E `protocol_parity_tests::f314_http3_session_resumption_across_workers` が、aofish（WSL2、16 CPU）でだけ
  `left: (200, Some(false)) right: (200, Some(true))` で落ちる（クライアントは 0-RTT を出したが、サーバが受けなかった。要求そのものは
  成功する）。落ちる接続の位置はばらばら（「connection 1」「connection 3」「connection 8」「connection 9」「after reload, connection 3」）。
  4 CPU の作業機では、同じ種類の接続 約 500 本で 1 回も出ていない。
- 壁時計（`CLOCK_REALTIME`）が戻ると、戻る直前に HTTP/3 のサーバが出したセッションチケットでは再開できない。サーバは完全な
  ハンドシェイクをし、0-RTT を断る。再開できないだけで接続と要求は成功する（運用では 1 回のフルハンドシェイクと 1 往復の遅れ）。
- 壁時計が戻るのは、NTP の step・VM の時刻同期など。aofish の WSL2 は約 31〜33 秒ごとに −0.89〜−1.45 秒戻る。
- TCP の TLS（rustls）は影響を受けない。

## 原因

- Linux の quiche の TLS は AWS-LC（他の OS は BoringSSL。どちらも同じ）。AWS-LC はセッションの時刻（`session->time`）を
  `gettimeofday` の秒で記録する（`ssl_get_new_session`。再開のときは `ssl_session_rebase_time`）。
- `ssl_session_is_time_valid` は、今の秒がチケットの発行の秒より前だと、そのチケットを捨てる（"Reject tickets from the future"）。
  サーバは再開せず、0-RTT は `ssl_early_data_session_not_resumed`（6）で断る。
- rustls（TCP の経路）はチケットの年齢を飽和の引き算で計算する（`rustls/src/msgs/persist.rs`）ので、時計が戻っても捨てない。
- クライアント（rustls・quinn）は一番新しいチケット（直前の接続のもの）を出すので、2 つの接続の間に時計が戻ると次の接続が壊れる。
  チケットを出したワーカーと受けたワーカーの組は関係ない（同じワーカー同士でも、別のワーカーでも起きた）。

## 確かめたこと

aofish（WSL2、16 CPU）で、`f314_http3_session_resumption_across_workers` だけを繰り返した（779dff75。記録は
`docs/artifacts/v0120-backlog/b526/investigation-report.md`）。

- 直す前の失敗の割合: 元のビルド（io_uring）で 40 回中 3 回。繰り返しの間に壁時計が 5 回戻り、落ちた回は必ずその 1 回を含み、
  戻らなかった回は 1 回も落ちていない（落ちなかった 2 回は、リロードの待ちの間と `session_resumption = "off"` の段に当たった）。
  計測を入れたビルドでは 30 回中 2 回（戻りは 3 回）。全体で約 7%。戻り 1 回が接続 1 本を壊す。
- `CLOCK_REALTIME` と `CLOCK_MONOTONIC` を比べると、aofish の WSL2 は約 31〜33 秒ごとに壁時計が −0.89〜−1.45 秒戻る。作業機は
  95 秒で 0 回（差 −2µs）。
- 計測のログ（サーバの `init_h3`）: 310 秒に再開してチケットを出した接続の次の接続（同じワーカー、クライアントが接続を閉じる間に
  時計が戻った）は 309 秒に着き、`resumed=false early_reason=6`。その次の、完全なハンドシェイクで出したチケットの接続は再開した。
  0-RTT を断る理由は、全部の実行で 2（受けた）・5（セッションなし＝新しいクライアント）・6 だけだった（ハンドシェイクのやり直し・
  チケットの年齢の差・トランスポートのパラメータ・ALPN の食い違いは 0 回）。
- 入れたり切ったりできる実験: `LD_PRELOAD` の仕掛けで veil のプロセスの `gettimeofday` を 1.5 秒ごとに 1 秒戻すと、直す前の
  ビルドで 10 回中 9 回失敗した（壊れた接続 11 本、全部 `early_reason=6`）。同じ仕掛けを読み込んで戻りを 0 にすると 10 回中 10 回
  成功した。
- 直した後（試しの clone。時計を quiche の中に置いた版で、時計は起動時の壁時計＋単調な経過）:

  | ビルド | 条件 | 成功 | 壊れた接続 | 繰り返しの間の自然な戻り |
  |---|---|---|---|---|
  | io_uring | 自然な時計 | 45 / 45 | 0 | 6 |
  | io_uring | 仕掛けあり | 10 / 10 | 0 | 1 |
  | `full,epoll` | 仕掛けあり | 10 / 10 | 0 | 1 |
  | `full,epoll` | 自然な時計 | 15 / 15 | 0 | 2 |

  仕掛けありのとき、veil は `gettimeofday` を 1 回も呼ばなかった（AWS-LC が壁時計を読まなくなった）。

## 修正

- vendoring の quiche（`third_party/quiche/README.veil.md` の 11）: `Config::set_session_clock(fn() -> Duration)`。QUIC の
  `SSL_CTX` に `SSL_CTX_set_current_time_cb`（BoringSSL・AWS-LC の両方にある）でコールバックを入れ、セッションの時刻を渡された
  関数から取る。コールバックは文脈のポインタを受け取らない（AWS-LC は `ssl` に NULL を渡す）ので、関数はプロセスで 1 つ
  （最初に登録した関数）にする。TLS ライブラリの中でこの時計を読むのはセッション・チケットの時刻（とチケットの暗号鍵の自動の
  作り直し。veil は自分の鍵を入れるので作り直しは起きない）だけで、X.509 の検証には使わない（Cargo.lock が固定する
  aws-lc-sys 0.45.0 と、0.46.0 のソースで確かめた。どちらも同じ）。
- veil（`src/http3_server/mod.rs`）: `h3_session_clock` = 戻らない壁時計。今の壁時計と、これまでに返した一番大きい値（プロセス
  共有の `AtomicU64`、マイクロ秒）の大きい方を返す（`never_backwards`。`fetch_max` 1 回で、ロックもアロケーションもしない）。
  壁時計が戻ると、追い付くまで同じ値を返す（戻った分だけ止まる）。進み方は壁時計のまま。`configure_quic_tls` が
  `set_session_tickets` の直後に `set_session_clock(h3_session_clock)` を呼ぶ（起動時と、`Config` を作り直す Linux 以外の
  証明書のリロード）。
- 試しの clone の修正（`fix-only.diff`）との違いは、時計の関数を veil が渡すこと（veil の単体試験で時計をずらせる）と、
  時計そのもの（下の「時計の選び方」）。

### 時計の選び方

この修正の最初の版は、起動時の壁時計＋単調な経過（`Instant`）を渡していた。レビューでこれを退けた。単調な時計は壁時計と
進み方が違う。壁時計を step で直しているホストでは進み方そのものがずれていて（aofish の WSL2 では
`CLOCK_REALTIME − CLOCK_MONOTONIC` が約 32 秒ごとに約 1 秒減る。約 3%）、サスペンドの間は単調な時計が進まない。サーバが数える
チケットの年齢は 0-RTT の検査でクライアントの数えた年齢と比べられ、差が 60 秒を超えると 0-RTT を断る
（`ssl_early_data_ticket_age_skew`）。aofish では、チケットの年齢が約 2,000 秒を超えると差が 60 秒に届く。ライブラリの既定の
壁時計なら、差は戻り 1 回分（約 1.5 秒）以内に収まる。選んだ戻らない壁時計がライブラリの既定と違うのは、壁時計がもう返した
値より後ろにいる間だけ。

### 単体試験（`http3_server::tests`）

- `test_b526_never_backwards_holds_the_largest_value`: `never_backwards` に 100, 105, 103, 104, 106, 106, 1 を順に入れると、
  100, 105, 105, 105, 106, 106, 106 を返す（最大値を保ち、大きい値が来たらそこへ進む）。
- `test_b526_h3_session_clock_never_goes_backwards`: 1 万回続けて読んで戻らず、最後の値と壁時計の差が 5 秒未満。呼ぶ前に読んだ
  壁時計以上であることは確かめない（2 回読む間に壁時計が戻り得る）。
- `test_b526_session_tickets_use_the_h3_session_clock`: `configure_quic_tls` を通したサーバと quiche のクライアントを同じスレッドで
  動かす。1 本目（完全なハンドシェイク）のチケットを、サーバの時計を 1 時間戻して 2 本目に出すと、サーバは再開しない
  （TLS ライブラリが veil の時計を読んでいる）。サーバの時計を元に戻し、2 本目で出したチケット（1 時間前の時刻。TLS 1.3 の
  セッションの有効期限は 2 日）で 3 本目は再開する。
  - 1 時間ずらすので、スレッドがどれだけ待たされても、1 本目のチケットの発行の秒は 2 本目のサーバの今の秒より後になる。
  - ずらし（このスレッドの `h3_session_clock` だけ）は、サーバの側の quiche（`process_datagram_segments` とサーバの接続の `send`）を
    動かす間だけ掛ける。クライアントの処理（`connect`・`set_session`・`send`・`recv`・`session`）はずらさない。クライアントまで
    ずらすと、クライアントは自分のチケットを未来のものと見て出さず、サーバが時計を無視しても 2 本目は再開しない（試験が何も
    確かめなくなる）。
  - クライアントも `set_session_clock(h3_session_clock)` で同じ時計を（ずらさずに）読む。本当の壁時計を読むと、2 本目と 3 本目の
    間に壁時計が戻ったとき、クライアントが 2 本目のチケットを捨てて 3 本目が再開しない（WSL2 の検証機と、そこでのイメージの
    ビルドの `cargo test --lib` で起こり得た）。

## 確認

2026-12-06、作業機（4 CPU、Linux 6.8）で、時計を戻らない壁時計に変えた版を確かめた。

- `cargo test --lib --features full -- http3_server::`: 43 件が通った（上の 3 件を含む）。同じ試験のバイナリで `http3_server::` を
  `--test-threads=8` で 30 回繰り返し、30 回とも通った（毎回 43 件）。
- 否定の確認: `configure_quic_tls` の `quic_config.set_session_clock(h3_session_clock);` を外すと、
  `test_b526_session_tickets_use_the_h3_session_clock` が 2 本目のアサートで落ちた（サーバが再開した。TLS ライブラリが本当の
  壁時計を読み、ずらした時計を見ない。メッセージは `a ticket issued after the session clock's "now" must be discarded`）。
  戻すと 43 件とも通る。
- 自己完結型 E2E `protocol_parity_tests::f31`・`http3_group_tests`（`--test-threads=4`、5 件。`f314_http3_session_resumption_across_workers`
  を含む）を 1 回回し、全部通った。後に残った veil は無い（`pgrep -x veil`）。作業機の壁時計は戻らないので、これは退行の無いことの
  確認で、修正の効き目は単体試験と上の aofish の表で確かめている。
- `cargo clippy --all-targets --features full -- -D warnings`・`--features full,epoll`、`cargo check --no-default-features`
  （`http3_server` は `http3` の feature が無いとコンパイルされないので、この変更は対象に入らない）、`cargo fmt --all -- --check`。

2026-12-06、コミットした版（72e53b96。main のコミットと同じ内容）を、問題の起きる aofish（WSL2、16 CPU。壁時計が約 32 秒ごとに
約 1 秒戻る）で繰り返した。

- `cargo test --lib --features full -- http3_server::tests::test_b526 --test-threads=8` を 30 回: 30 回とも通った（落ちる 0 回）。
- `cargo test --test standalone_e2e --features full -- f314_http3_session_resumption_across_workers` を 80 回続けて: 80 回とも通った
  （落ちる 0 回。349 秒。壁時計が戻ったのは約 10 回）。直す前は同じ試験が約 7%（40 回中 3 回・30 回中 2 回）落ちた。
- Windows（10.0.26300。BoringSSL の経路、`libc::timeval` は c_long・c_long）: `cargo test --lib --no-default-features --features full-windows`
  で `test_b526_*` の 3 件が通った（lib の試験は全部で 1334 件が通った）。macOS（arm64）と Windows のビルドは bindings の workflow も通った。
- 「確かめたこと」の表（直した後）は試しの clone の、時計を quiche の中に置いた版（起動時の壁時計＋単調な経過）で取った。コミットした版
  （時計の関数を veil から渡し、戻らない壁時計）の結果は、この節の上の 3 項目。

## 残り

- Linux 以外: Windows はコンパイルでき、3 件の単体試験が通った。macOS は bindings の workflow でコンパイルできただけで、単体試験は
  回していない。BSD はビルドも試験もしていない。
- 壁時計が大きく戻ったとき（60 秒を超える戻り）は、追い付くまで時計が止まり、その間に出したチケット・またいだチケットの年齢を
  サーバは短く数えるので、0-RTT は年齢の検査で断られ得る（再開はできる。ライブラリの既定の壁時計では、その間のチケットは再開も
  できなかった）。
- `test_f280_zero_rtt_request_waits_for_handshake`（quiche 同士の単体試験。セッションの時計を入れない設定）も理屈の上では同じ理由で
  落ち得るが、窓がミリ秒なので見込みは低い。

## 関連

- [F-314](../features/F-314-http3-tls-settings-parity.md)（HTTP/3 のチケット鍵の共有・`session_resumption`。この試験の元）・
  [B-525](B-525-rng-first-use-on-worker.md)（同じ試験の別の失敗）・
  [B-357](B-357-wrk-rps-wall-clock-jump.md)（同じ WSL2 の壁時計の戻りが wrk の `Requests/sec` を揺らした）
