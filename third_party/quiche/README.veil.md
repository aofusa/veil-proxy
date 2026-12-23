# third_party/quiche — veil 向け vendoring（F-172）

## 由来

crates.io の [`quiche` 0.24.9](https://crates.io/crates/quiche/0.24.9) をそのままコピー
（`~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/quiche-0.24.9/` から）。
取り込んだのは `Cargo.toml` / `COPYING` / `README.md` / `include/` / `src/` のみ。
`deps/`（boringssl ソース 20MB）・`examples/`・`Cargo.lock`・`Cargo.toml.orig` は
取り込んでいない（lib の試験が読む `examples/` の証明書は、試験の台本が取り出す。差分 18）。veil は quiche を `default-features = false`（Linux）または
`boringssl-boring-crate`（非 Linux）で使い、どちらも `boringssl-vendored` を有効にしない
ため `deps/boringssl` を参照しない。

ルート `Cargo.toml` の `[patch.crates-io]` で全ターゲットの `quiche` をこのディレクトリに
差し替える（パッケージ名・バージョンは crates.io と同一。`Cargo.toml` 側の feature 指定は無変更）。

## 差分

### 1. `src/lib.rs`: STREAM フレームの詰め合わせ

`Connection::send_single` の STREAM フレーム生成ループ末尾:

```diff
-                #[cfg(feature = "fuzzing")]
-                // Coalesce STREAM frames when fuzzing.
+                // veil: STREAM フレームを常に同一パケットへ詰める（upstream は fuzzing 時のみ）。
                 if left > frame::MAX_STREAM_OVERHEAD {
                     continue;
                 }
```

upstream は fuzzing ビルド以外では **1 パケットに STREAM フレームを 1 つ**しか入れない。
大きなボディでは 1 ストリームでパケットが埋まるので差は出ないが、**小さい応答を多数多重化する
HTTP/3**（h3load `-c64 -m32` で 3B 静的配信）では、1 リクエストにつき 1 パケット
（`sendto` + AEAD 暗号化 + ヘッダ保護）がかかる。

FreeBSD 14.3 aarch64（QEMU/HVF、`tools/perf/freebsd/syscalls_per_req.sh h3_file`）での実測:

| | sendto/req | 合計 syscall/req | 対 nginx スループット |
|---|---|---|---|
| upstream | 1.012 | 1.71 | 0.86 |
| 本差分 | 0.143 | 0.75 | 0.98 |

（nginx は `sendmsg` 0.219/req。複数応答を 1 パケットへ詰めている。）

この経路は upstream の fuzzing ビルドで常用されており（複数フレームを詰めても `left` は
`push_frame_to_pkt!` が減算するため境界は守られる）、ロジック自体は upstream 由来である。
incremental ストリームの末尾への並べ替え（ラウンドロビン）も従来どおり行われる。

試験（B-742）: upstream の `stream_round_robin`・`stream_reprioritize` はパケットごとにストリームが 1 つと決めて
送る順を確かめるので、`src/tests.rs` ではパケットの中の STREAM フレームの順（全部の並びの一致と、後に送る物が無いこと）で
確かめる形に直した。`b742_coalesced_stream_frames_follow_priority`（veil の試験）は、詰めたパケットの中の順が
urgency の順・同じ urgency の非 incremental は ID の順・incremental はその後ろで送った順になることを確かめる
（veil の HTTP/3 の応答の順がこの順に頼る）。パケットをまたぐ incremental の順の回し方は upstream の `stream_priority` が
確かめる。

### 2. `Cargo.toml`

- `[[example]]`（`examples/` を取り込んでいないため存在しないファイルを指す）を削除した。
- `[lib] crate-type` を `["lib", "staticlib", "cdylib"]` から `["lib"]` にした（F-184）。
  cargo は依存クレートでも列挙された全 crate-type をビルドするため、C 向け FFI の
  静的ライブラリと共有ライブラリを毎回作っていた（veil は Rust API しか使わない）。
  cargo-zigbuild 0.23.4（zig 0.16）の macOS クロスビルドでは、この cdylib のリンクが
  `unable to read exported symbols list '-dead_strip'` で失敗し、`full` の macOS ビルドが
  通らなくなっていた。rlib だけにするとリンク自体が無くなり、全ターゲットでビルドも短くなる。
- あわせて `src/build.rs` の macOS 向けの `cargo:rustc-cdylib-link-arg` を出さないようにした（cdylib が無いので
  意味が無く、macOS のビルドのたびに cargo の警告になる。v0.8.0）。

それ以外は無変更。

### 3b. `src/lib.rs`: 呼び出し側が渡す「今」（`Connection::set_time_hint`、v0.8.0）

`recv`・`send`・`timeout`・`on_timeout` は呼ばれるたびに `Instant::now()` を読む（54KB の応答 1 つで約 60 回）。
veil は 1 回の受信の束・1 接続ぶんの送出の束で 1 回だけ時刻を読み、`set_time_hint(Some(now))` で渡してから
呼び、終わったら `set_time_hint(None)` に戻す。`Connection` に `time_hint` を足し、上の 4 か所の
`Instant::now()` を `self.now()`（ヒントがあればそれ、無ければ `Instant::now()`）にした。

### 3c. `src/h3/mod.rs`: `send_body_zc` が誤った STREAM_DATA_BLOCKED を送る（v0.8.0）

`send_body_zc` は本文のバッファの全長を `stream_send_zc` に渡し、書く量を `Some(body_len)` で絞っていた。
`stream_do_send` は渡されたバッファの全長を「送りたい量」として扱うので、ストリームの容量で `body_len` に
切られると流量制御で止まったと見なし、相手の上限で STREAM_DATA_BLOCKED を送る。その上限は最終的なサイズより
大きいので、ngtcp2（h2load・curl 等）は FINAL_SIZE_ERROR で接続を閉じていた（quinn は無視する）。
`body_len` に切ったバッファを渡し、残りは元のバッファを `split_at(n)` して返すようにした。

### 4. `src/lib.rs`: 予約ビットの検査（B-100）

`Connection::recv_single` で、ヘッダ保護を外した先頭バイトを `decrypt_hdr` 直後に控え、
ペイロードの復号（＝認証）と重複判定の後に予約ビット（ロングヘッダ `0x0c`・ショートヘッダ
`0x18`）が 0 でなければ `Error::InvalidPacket`（= PROTOCOL_VIOLATION の CONNECTION_CLOSE）
を返す。RFC 9000 §17.2 / §17.3.1 の MUST で、upstream は検査していない（h3spec の
「reserved bits in Handshake/Short are non-zero」で検出）。認証後にだけ判定するので、
偽造パケットで接続を切らせることはできない。`grep -n 'veil: RFC 9000' src/lib.rs`。

### 5. aws-lc-sys の Rust のバインディング経由の FFI（`aws-lc-sys` feature、F-243、0.24.9-veil.2）

upstream は BoringSSL の関数を `extern "C" { .. }` で宣言し、その名前のシンボルをリンク時に要求する。veil は Linux で
rustls と同じ aws-lc-sys を使うので、以前は aws-lc-sys を接頭辞無し（`AWS_LC_SYS_NO_PREFIX=1`）でビルドして名前を合わせていた。
この値は環境変数でしか渡せず、veil を依存にする利用者にも `.cargo/config.toml` の `[env]` を要求していた。

- `Cargo.toml`: feature `aws-lc-sys = ["dep:aws-lc-sys"]` と、optional の依存 `aws-lc-sys`（`>=0.45, <0.48`、`ssl`・`bindgen`。
  veil 本体と同じ。`links` があるので必ず 1 つの版になる）。
- `src/veil_ffi.rs`（新規）: マクロ `veil_ffi!`。feature が無ければ今までと同じ `extern "C"` を出す。feature があれば、各宣言を
  同じ名前・同じシグネチャの `#[inline(always)] unsafe fn` にし、`aws_lc_sys::<名前>` を呼ぶ。aws-lc-sys の bindgen は
  名前から接頭辞を外して `#[link_name = "aws_lc_<版>_<名前>"]` を付ける（接頭辞無しのビルドでは付けない）ので、
  接頭辞の有無を aws-lc-sys が吸収する。型の違いは `Conv` で埋める:
  - 不透明な型のポインタ: `cast`
  - コールバック（`Option<extern "C" fn>`）と `*const c_void` で宣言した `SSL_get_ex_new_index` の引数: 大きさを確かめて `transmute_copy`
  - `crypto::Level` ↔ `c_uint`、`ssl_early_data_reason_t` ← `c_uint`（後者は `src/tls/boringssl.rs` の型の隣）
  - `ERR_error_string_n` の戻り値（aws-lc はポインタを返す）は捨てる
  - 名前が違う `sk_num`・`sk_value` は `OPENSSL_sk_num`・`OPENSSL_sk_value` を呼ぶ（`veil_ffi::sys`）
- `src/lib.rs`: `#[macro_use] mod veil_ffi;`。
- `src/tls/mod.rs`・`src/tls/boringssl.rs`・`src/crypto/mod.rs`・`src/crypto/boringssl.rs`・`src/rand.rs`: `extern "C" {` を
  `veil_ffi! {` にしただけ（中の宣言は upstream のまま）。

quiche を上げるときは、この 5 つの宣言の塊を upstream の新しい宣言で置き換えて `veil_ffi! {` に戻す。宣言が増えて
aws-lc-sys に同じ名前が無い・型が合わない場合はコンパイルエラーになるので、`sys` か `Conv` に足す。

### 6. FFI の解放済みの領域の参照（GHSA-mh64-ph39-mrc9 / CVE-2026-11941、F-277、0.24.9-veil.3）

upstream の 0.29.2 の修正を `src/ffi.rs`・`include/quiche.h` へ取り込んだ。`quiche_connection_id_iter_next` は反復子の要素を
複製して返していた（関数を抜けると解放される）ので、反復子が持つ要素を指す。`quiche_conn_retired_scid_next` は取り出した ID を
解放してからポインタを返していたので、upstream と同じ `quiche_conn_retired_scid_iter`（ID を反復子に移し、
`quiche_connection_id_iter_free` で解放する）に替えた。C の FFI は `ffi` feature のときだけビルドされ、veil は使わない
（影響は無かった）。`grep -n 'veil: GHSA' src/ffi.rs`。

### 7. HTTP/3 のフレームの事前確保・QPACK の上限・PathEvent（GHSA-4fgf-9xrr-88gf / CVE-2026-12523、GHSA-4q5x-gp38-rfp4 / CVE-2026-12707、B-255・B-256、0.24.9-veil.4）

upstream の 0.29.3 の 7 コミットを 0.24.9 の上へ順に cherry-pick し（`stream.rs` の衝突は `use crate::range_buf::BufFactory`
（0.24.9 の名前）と、0.24.9 に無い補助関数 `critical_stream_closed` を足して解消）、その差分を当てた:
`b732cbfa97`（h3: enforce frames size limit early）、`1e0e53767a`（h3: avoid allocating state buffer when skipping unknown frames）、
`1b52c6b05d`（h3: add configurable max size for PRIORITY_UPDATE frames。`include/quiche.h` は当てていない）、
`9be0e4fa18`（h3: implement a default for SETTINGS_MAX_FIELD_SECTION_SIZE。既定 32KiB。veil は `[http3] max_field_section_size`
（既定 64KiB）で上書きする）、`8215ecdd74`（qpack: fix size calculation when decoding。`octets` 0.3.6 の
`get_huffman_decoded_with_max_length` を使うので `Cargo.toml` の `octets` を 0.3.6 以上にした）、`f61d62d94e`（h3: incrementally
allocate state buffer for large frames）、`439795b00f`（fix: bound PathEvent queue by deferring events until path insertion）。
上流の試験もそのまま入る（回し方は差分 18）。veil 側は `path_event_next()` を受信のたびに取り出す。

### 8. `src/packet.rs`・`src/lib.rs`: パケット番号を飛ばす頻度（`Config::set_pn_skip_policy`、F-306、0.24.9-veil.5）

upstream は楽観的 ACK（受け取っていないパケットの ACK。RFC 9000 §21.4）を見つけるため、ハンドシェイクの後は飛ばした番号が
確かめられる（相手がそれより大きい番号を ACK する）たびに次の番号を飛ばす（`PktNumManager`。輻輳窓の 0.5〜2 倍のパケットごと、
およそ 1 往復に 1 回）。飛ばした番号は相手の受信の記録に接続の終わりまで穴として残り、ngtcp2（h2load・curl）は受け取るパケットごとに
その穴を線形に探す（`ngtcp2_ksl`。穴は 256 個まで残る）。コンテナ間の 54KB の静的配信（h2load の HTTP/3）で、飛ばさないと
負荷側の 1 要求の CPU が下がり rps が 1〜2 割上がった。

- `packet.rs`: `pub enum PnSkipPolicy { EveryRound（既定。upstream と同じ）, OnCwndGrowth, Off }` と
  `PktNumManager::with_policy`。`OnCwndGrowth` は、輻輳窓が「最後に確かめた窓」の 2 倍に達したときだけ次を仕掛ける。確かめた窓は、
  仕掛けてから確かめるまでの間の最小の窓（送るたびに `min`）と、確かめた ACK の損失を反映した後の窓の小さい方
  （`on_skip_pn_validated(cwnd)`）。窓が伸びる間（スロースタート）はおよそ 1 往復に 1 回確かめ、伸びなくなった接続には穴を足さない。
  損失を隠す相手は、次に確かめるまでに窓を確かめた窓の 2 倍までしか広げられない。
- `lib.rs`: `Config::set_pn_skip_policy`、接続の生成で `PktNumManager::with_policy(config.pn_skip_policy)`、ACK の処理で確かめたら
  `on_skip_pn_validated(p.recovery.cwnd())`（upstream は `set_skip_pn(None)`）、`pub use crate::packet::PnSkipPolicy`。
- 既定（`EveryRound`）の挙動は upstream と同じ（`set_skip_pn(None)` と同じく次を仕掛ける）。veil は `[http3] skip_packet_numbers`
  （既定 `"on_growth"`）で選ぶ。`grep -n 'veil:' src/packet.rs`。

### 9. `src/tls/boringssl.rs`・`src/tls/mod.rs`・`src/lib.rs`: セッションチケットの数と TLS 1.3 の暗号（F-314、0.24.9-veil.5）

veil の `[tls] session_resumption`・`tls13_tickets`・`cipher_suites` を HTTP/3 にも効かせるための設定の口（upstream に無い）。

- `Config::set_session_tickets(n)`: `n` 枚のチケットを送る（`SSL_CTX_set_num_tickets`）。`0` は `SSL_OP_NO_TICKET`
  （チケットを出さず、受け取ったチケットも使わない。再開も 0-RTT もしない）。BoringSSL・AWS-LC の両方にある。
- `Config::set_tls13_ciphersuites(list)`（`aws-lc-sys` feature だけ）: TLS 1.3 の暗号を絞る（`SSL_CTX_set_ciphersuites`。
  AWS-LC の TLS 1.3 のサーバは暗号を選ぶときにこの一覧だけを見る）。BoringSSL には TLS 1.3 の暗号を絞る口が無い
  （veil は Linux 以外で絞る設定を起動時に拒否する）。
- 宣言は `veil_ffi!` の中（`grep -n 'veil:' src/tls/boringssl.rs src/tls/mod.rs`）。チケットの鍵は upstream の
  `Config::set_ticket_key` を使う（veil が全ワーカーで共有し、6 時間ごとに作り直す）。

### 10. `src/stream/mod.rs`・`src/ranges.rs`: 片付けたストリームの ID を範囲で持つ（F-324、0.24.9-veil.5）

upstream の `StreamMap` は、完了して片付けたストリームの ID を `HashSet<u64>`（`collected`）に入れ、相手が同じ ID のストリームを
作り直せないようにする。集合は接続の終わりまで縮まず、ストリーム 1 本ごとに 1 項目増える（HTTP/3 は要求 1 つで 1 本）。aofish の
h2load-h3（`Respond`、`-c 16 -m 64`、30 秒・約 580 万要求）でサーバのピークの RSS が 131 MB（変更後 56 MB）になり、ストリームを
作るたびの検索（`get_or_create`）と集合の作り直し（倍々の再確保と写し）が CPU の数 % を使っていた。

- `ranges.rs`: `RangeSet::contains(item)`。
- `stream/mod.rs`: `collected` を、ストリームの種類（`id & 3`）ごとの通し番号（`id >> 2`）の `RangeSet` 4 つにした
  （`CollectedStreams`）。同じ種類のストリームは番号の順に開かれ、ほぼ順に終わるので、片付けた番号は少しの範囲にまとまる
  （隣り合う範囲は `RangeSet` がつなぐ）。範囲の切れ目になるのは、まだ開いているストリームと、相手が番号を飛ばして暗黙に開いた
  まま使わないストリームだけで、どちらもストリームの数の上限に数えられる（quiche は相手のストリームを片付けたときにだけ上限を
  戻す）ので、範囲の数は上限で抑えられる。`RangeSet` の容量は無制限にする（古い範囲を捨てると、片付けたストリームを作り直せてしまう）。
- 作り直しの拒否と `is_collected` の結果は upstream と同じ。`grep -n 'veil:' src/stream/mod.rs src/ranges.rs`。

### 11. `src/tls/boringssl.rs`・`src/tls/mod.rs`・`src/lib.rs`: セッションの時計（`Config::set_session_clock`、B-526、0.24.9-veil.5）

BoringSSL・AWS-LC はセッションの時刻（`session->time`）を壁時計（`gettimeofday`）の秒で記録し、今の秒がチケットの発行の秒より
前だと、そのチケットを捨てる（`ssl_session_is_time_valid` の "Reject tickets from the future"）。壁時計が戻ると（NTP の step・VM の
時刻同期。WSL2 は約 32 秒ごとに約 1 秒戻る）、戻る直前に出したチケットでは再開できず、完全なハンドシェイクになり 0-RTT も断る。
TCP の経路の rustls は差を飽和の引き算で計算するので影響を受けない。

- `src/tls/boringssl.rs`: `SSL_CTX_set_current_time_cb` の宣言（`veil_ffi!` の中。BoringSSL・AWS-LC の両方にある）。
- `src/tls/mod.rs`: `Context::set_session_clock(fn() -> Duration)`。コールバックは文脈のポインタを受け取らない（AWS-LC は `ssl` に
  NULL を渡す）ので、関数はプロセスで 1 つの `OnceLock`（`SESSION_CLOCK`）に入れ、最初に登録した関数を全部の `SSL_CTX` が使う。
  コールバック（`session_clock_cb`）はその値を `timeval` に書く。
- `src/lib.rs`: `Config::set_session_clock`（`tls_ctx` へ渡すだけ）。
- 時計の関数は呼び出し側が渡す（UNIX エポックからの時間で、戻らないこと）。veil は戻らない壁時計を渡す
  （`http3_server::h3_session_clock`。今の壁時計と、これまでに返した最大値の大きい方。進み方は壁時計のまま）。
- TLS ライブラリの中でこの時計を読むのは、セッションの作成・付け替え・有効の判定・キャッシュの期限、TLS 1.3 のチケットの年齢、
  クライアントの pre_shared_key の年齢、TLS 1.2 のサーバの乱数の時刻、DTLS のタイマー、チケットの暗号鍵の自動の作り直し
  （`ssl_ctx_rotate_ticket_encryption_key`。veil は自分の鍵を入れるので作り直しは起きない）だけで、X.509 の検証には使わない
  （Cargo.lock が固定する aws-lc-sys 0.45.0 と、0.46.0 のソースで確かめた。どちらも同じ）。
  `grep -n 'veil:' src/tls/boringssl.rs src/tls/mod.rs`。

### 12. `src/lib.rs`: DATA_BLOCKED は接続の上限ごとに 1 回（失ったら送り直す・時々送るのはアプリケーションが決める）（B-649、0.24.9-veil.5）

upstream は、接続の送信の枠（相手の MAX_DATA）に収まらない送信（`stream_send` の中と `stream_writable`）のたびに
`blocked_limit = Some(max_tx_data)` を立て、次の `send()` が DATA_BLOCKED を載せた ACK を求めるパケットを作る。上限が変わって
いなくても送信を試みるたびに立て直す。失った DATA_BLOCKED は送り直さない（損失の処理に枝が無い）。

veil の HTTP/3 のメインループは、枠を待つ応答（送り直しを待つ見出し・本文・FIN・トレーラ、直接の応答の送り残し）を、接続が
ダーティになるたびに送り直す。パケットを送った接続はダーティに戻る（`send_pending_packets`）ので、upstream の動きでは
「送り直す → DATA_BLOCKED が立つ → 送る → ダーティ → 送り直す」が眠らずに回り、クライアントが枠を返すまで DATA_BLOCKED の
パケットを出し続ける（B-649）。veil の側で止めるには、全部の送る所（中継・溜める経路・ハンドラ・トンネル・直接の応答と、h3 層の
`stream_writable`）の前で接続の枠を確かめる必要があり、送れる送信の経路に確かめが増える。quiche の中なら、枠に収まらない枝に
比較 1 つで済む。

- `Connection::data_blocked_sent_at`（最後に DATA_BLOCKED を書いた上限）。DATA_BLOCKED をパケットに載せたときに記す。まだ送って
  いないバイトを取り戻したとき（`stream_shutdown(Write)`・相手の STOP_SENDING。`tx_data` が下がり、上限は同じまま枠が空く）は
  消す（次に枠に収まらない送信が、新しく 1 回送る）。
- 枠に収まらない送信（`stream_send` の中・`stream_writable`）は、`max_tx_data` が `data_blocked_sent_at` と違うときだけ
  `blocked_limit` を立てる。上げてもらった上限を使い切れば、新しい上限で 1 回送る。
- 損失の処理: 失った DATA_BLOCKED の上限がまだ `max_tx_data` なら `blocked_limit` を立て直す（送り直す）。
- STREAM_DATA_BLOCKED（ストリームごと）は upstream も 1 回（`send.blocked_at`）なので変えていない。
- `Connection::rearm_data_blocked()`（pub）: RFC 9000 §4.1 の「流量制御で止まった送り手は、ACK を求めるパケットが飛んでいない
  とき DATA_BLOCKED を時々送る」（SHOULD。黙った相手でもアイドルの期限で接続が閉じないため）の 1 回分。最後に DATA_BLOCKED を
  書いてから相手の上限が動いておらず（`data_blocked_sent_at == Some(max_tx_data)`。その後にバイトを取り戻していれば None）、
  DATA_BLOCKED を積んでおらず、どの経路にも飛んでいるパケットが無い（`recovery.bytes_in_flight() == 0`。ACK だけのパケットは
  飛んでいる数に入らない）ときだけ `blocked_limit` を立てて `true`。今まさに送信が接続の枠を待っているかは確かめない（呼び出し側が
  送れない応答のあるときだけ呼ぶ）。`tx_data == max_tx_data` は条件にしない（枠より大きい見出しは、枠が少し残ったまま止まる）。
  周期は呼び出し側が決める。upstream には時々送る仕組みが無く、送信を試みるたびに立てるのがその代わりだった（上の
  空回りの元）。veil は送れない状態の見回り（`src/http3_server/mod.rs` の `check_stalled_bodies`、1 秒ごと）で、送れない応答が
  残っているときだけ呼ぶ（1 秒に 1 つまで。ループの周回では呼ばない）。
- 計測（2026-12-13、aofish の WSL2・io_uring、自己完結型 E2E `b649_h3_flow_blocked_response_does_not_spin`。quinn のクライアントの
  接続の受信のウィンドウ 64 KB で 1 MB の応答を求め、読まずに 2 秒止めた間にクライアントが受けた datagram の数と、veil の CPU の
  刻み〈10ms。2 秒で 200 が 1 コアを使い切った値〉。中継・溜める経路・静的配信の順）:

  | 木 | datagram | CPU の刻み |
  |---|---|---|
  | 修正の前（f483b4a1 に試験を足した木） | 32,724・24,797・25,961 | 189・191・192 |
  | 最終の木から 12 だけを戻した木 | 25,208・25,420・24,410 | 191・190・191 |
  | 上限ごとに 1 回だけ（時々送らない） | 0・0・0 | 2・1・1 |
  | 最終の木（見回りごとに 1 つ） | 2・2・3 | 1・0・1 |

  最終の木の datagram は見回りの DATA_BLOCKED が 2 つずつと、静的配信の 1 つは DATA_BLOCKED の ACK が遅れたとき（quinn は
  ACK を 25ms 遅らせ、quiche の PTO はほぼ同じ長さ）の quiche の PTO の PING。
- `grep -n 'veil:' src/lib.rs` の B-649 の 9 か所（フィールド・コンストラクタの初期値・損失の処理・DATA_BLOCKED を書く所
  〈`data_blocked_sent_at = Some(limit)`。外しても通るが空回りが戻り、`rearm_data_blocked` が常に false になる〉・`stream_send` の
  中・`stream_shutdown(Write)` の取り戻し・`stream_writable`・`rearm_data_blocked`・STOP_SENDING の取り戻し）。

### 13. `src/stream/recv_buf.rs`: FIN の後のリセットで捨てた本文をリセットとして返す（B-648、0.24.9-veil.5）

upstream の `RecvBuf::reset` は、読んでいない本文を捨て（`data.clear()`）、読み取りの位置を終わりの位置に置き
（`off = final_size`）、アプリケーションに知らせる印（長さ 0・fin の `RangeBuf`）を `write()` で積む。ところが FIN が既に
届いていると（`fin_off` が Some。RFC 9000 §3.2 の Size Known・Data Recvd）、`write()` は空の `RangeBuf` を先頭の
`if self.fin_off.is_some() && buf.is_empty()` で捨てるので、印が積まれない。読めるデータが無く（`stream_readable` は偽、
`stream_recv` は `Done`）、`stream_finished` は真になり、h3 の `poll` は Finished を返す。アプリケーションには、読んでいない
本文が黙って消えたストリームがきれいに終わったように見える。veil は上流が遅く本文の読み取りを止めている間（または本文と FIN と
リセットが同じ束で届いたとき）に要求を取りやめられると、捨てられた本文の手前で上流へ本文の終わりを送っていた（B-648）。RFC 9000 §3.2 では、Size Known で受けたリセットは Reset Recvd へ移り（アプリケーションにはリセットとして
知らせる）、Data Recvd で受けたリセットの扱いは実装に任される（データを渡すか、リセットとして知らせる）。upstream はどちらでも
データを捨てたうえでリセットも知らせない。

- FIN が既に分かっていて、アプリケーションがまだ終わりの位置まで読んでいなかった（リセットの前の `off < final_size`。
  受信を止めた〈`drain`〉ストリームは除く）ときは、印を `data` へ直接積む（`write()` を通さない）。`stream_recv` が
  `StreamReset` を返す。h3 の `poll` は、フレームの境目・HEADERS フレームの途中なら Reset のイベントを返すが、DATA フレームの
  途中では Data の後に Finished を返す（`recv_body` は `Done`。`poll` の最初の Finished の取り出しはリセットを確かめない）。
  アプリケーションは、Finished を本文の終わりとして扱う前に `stream_readable` と `stream_recv(&mut [])` でリセットを確かめる
  （veil の `request_reset_pending`。この確かめを外すと B-648 が戻る）。
- 終わりの位置まで読み終えていたら（要求は揃っている）、これまでどおり何もしない（`Done`・Finished）。
- 捨てた本文の接続の流量制御の枠は、upstream と同じく相手へ返る（`RecvBufResetReturn::consumed_flowcontrol` が読んでいない
  バイトを数え、`RESET_STREAM` の処理が `flow_control.add_consumed` する。リセットの前に FIN が届いていたかに依らない）。
- `grep -n 'veil:' src/stream/recv_buf.rs`（`reset` の 2 か所と、試験 `reset_after_fin_with_unread_data`）。

### 14. `src/lib.rs`: 送信の側に FIN を書いたかを副作用なしに尋ねる（`Connection::stream_fin_written`、B-650、0.24.9-veil.5）

veil は、表に無いストリーム（見出しを処理する前にリセットされた要求）のリセットで応答の側を閉じる。すぐに応えた要求（応答の FIN を
quiche へ渡した。まだ送っていない・ACK を受けていないことがある）は閉じてはいけないので、FIN を書いたかを尋ねる。upstream には
副作用の無い尋ね方が無い（空の `stream_send(id, b"", false)` はストリームの送れない印〈`blocked_at`〉を消し、ストリームが無ければ
作る）。`stream_fin_written` はストリームを読むだけで、アプリケーションが FIN を書いた（`send.is_fin()`）、かつリセット
（`stream_shutdown(Write)`）でも相手の STOP_SENDING でもないときだけ `true`。quiche が持っていないストリーム（開いていない・
片付けた）は `false`。`grep -n 'veil:' src/lib.rs` の `stream_fin_written`。

### 15. `src/stream/mod.rs`・`src/lib.rs`・`src/h3/mod.rs`: トランスポートが片付けたストリームの h3 の項目を消す（B-695、0.24.9-veil.5）

h3 の層の `Connection::streams`（ストリームごとの `h3::stream::Stream`。PRIORITY_UPDATE の値も持つ）の項目を消すのは、送る側の
5 か所（`send_headers` の 2 つ・`do_send_body`〈`send_body`・`send_body_zc`〉の 2 つ・`send_grease_frames`）の「受け取る側が
終わっていれば」（`stream_finished`）だけだった。そこを通らずに終わるストリーム（見出しの前・後に相手がリセットした要求、要求の
本文が終わる前に応答の FIN を書いた要求、アプリケーションがトランスポートの `stream_shutdown` で閉じた要求、クライアントの役の
要求）の項目は、トランスポートのストリームが片付いた（`StreamMap::collect`）後も接続が終わるまで残った。相手はリセットを送るだけで
サーバのメモリを増やせた（veil の確かめで 256 本のリセットで 260 項目）。

- `stream::Stream::h3_released`（既定は偽）: h3 の層がこのストリームの項目を持たない印。
- `Connection::stream_finished_release()`（`pub(crate)`）: 上の 5 か所で `stream_finished()` の代わりに呼ぶ。探しは同じ 1 回、
  戻り値も同じで、真のときに印を付ける。ただし相手がリセットしたストリーム（`RecvBuf::is_reset()`。RESET_STREAM を受けたか。
  読み 1 回と分岐 1 回）には付けない。読んでいないリセットでも `stream_finished()` は真になり、h3 の `poll()` がリセットを
  読むときに項目を作り直すので、リセットされたストリームは読んだかに依らず片付けで知らせる。リセットされていなければ、
  読んでいない本文の残る受け取る側は終わっていない（`stream_finished()` が偽）ので印は付かない。
- `StreamMap::collect()`: `set_report_unreleased(true)` のとき（h3 の `send_settings()` が入れる。既定は切）、印の無い
  ストリームの ID を `unreleased_collected` に積む。普通に終わった要求は積まない（分岐 1 つ）。
- `h3::Connection::poll()` が最後に `Done` を返す直前（アプリケーションは `Done` まで呼ぶので、イベントの束ごとに 1 回）: 積まれて
  いれば（`has_unreleased_collected()`。読み 1 回と分岐 1 回）取り出して `streams` から消す（`#[cold]
  forget_collected_streams()`）。PRIORITY_UPDATE の値は項目と一緒に消える。始めの `local_error` での `Done`（接続を閉じた後）
  では消さない（項目は接続と一緒に消える）。片付けから消すまでの間に残る項目は、遅れて来た `send_*()` を誤り（トランスポートが
  ストリームを知らない `InvalidStreamState`。その枝が項目を消す）にするだけで、片付いた ID への PRIORITY_UPDATE は upstream のまま
  `is_collected()` で捨てる。`finished_streams`（まだ返していない Finished のイベント）は消さない（`poll()` が 1 つずつ返し、
  `Done` の前に空になる。消すとアプリケーションが待つ Finished が届かない）。
- `process_frame()` の `Frame::PriorityUpdateRequest`: 項目を作り直す（応答を終えて項目を消した、まだ片付いていない
  ストリームへの PRIORITY_UPDATE）ときは、トランスポートのストリームの印を消す。片付いた ID への PRIORITY_UPDATE は
  upstream のまま `is_collected()` で捨て、まだ開いていない ID の項目は upstream の検査（`max_streams_bidi() * 4` を超えない）で
  ストリームの数の上限（と、その 1 つ先の ID）までに限られる。
- `h3::Connection::stream_entries()`（`#[doc(hidden)]`）: 項目の数。veil の単体の試験だけが使う（データの経路では呼ばない）。
- 試験: `h3::tests` の `b695_*`（`grep -n 'B-695' src/h3/mod.rs`）。

普通に終わる要求に足したのは、消す所の印の書き込み 1 つとリセットの確かめ（読み 1 回と分岐 1 回）、`collect()` の分岐 1 つ、
`poll()` の束ごとの読み 1 回と分岐 1 回、`Stream::new()` の印の初期化（veil の h3_file_3b の命令数は B-695 の「費用」）。再適用は
`grep -rn 'B-695' src/` と、消す 5 か所の `grep -n 'stream_finished_release' src/h3/mod.rs`。upstream がトランスポートの片付けを
h3 の層へ伝えるようになったら外す。

### 16. `src/stream/mod.rs`・`src/lib.rs`: 読むのをやめたストリームを、受け取る側が後で終わったときに片付ける（B-700、0.24.9-veil.5）

トランスポートがストリームを片付ける（`StreamMap::collect()`。相手が開いたストリームならクレジットを返す）のは、こちらの送ったもの
（STREAM の FIN・RESET_STREAM）の ACK を受けたとき、アプリケーションが読んだとき（`stream_recv()`）、送る側の `StreamStopped` を
返したときだけで、受けた RESET_STREAM・STREAM（FIN）では片付けない。アプリケーションが読むのをやめた（`stream_shutdown(Read)`。
STOP_SENDING）ストリームは読めるようにならないので、送る側の FIN が ACK された後で受け取る側が終わる（相手の RESET_STREAM・FIN）
と、どこも片付けず、相手のクレジットが戻らない。そうした要求が `initial_max_streams_bidi` 件に達した接続は、新しい要求を開けなくなる
（相手の `stream_send()` が `StreamLimit`）。相手が開いた単方向のストリームを h3 の層が読み捨てた（知らない型）場合も同じ。

- `stream::Stream::is_drained_and_complete()`: 読むのをやめていて（`RecvBuf::is_draining()`）、両方の側が終わり（`is_complete()`）、
  送る側がリセットされていない（`SendBuf::is_shutdown()`・`is_stopped()` が偽。送る側を FIN で終え、その ACK を受けた）か、送る側の
  RESET_STREAM の ACK を受けた（`SendBuf::is_reset_acked()`。17 で足した。相手が止めた送る側は、アプリケーションに知らせた後だけ）。
  送る側をリセットしたストリームは、こちらの RESET_STREAM の ACK の前には片付けない（片付けた後に失われた RESET_STREAM は
  送り直さない）。その ACK で片付くか、ACK の後に受け取る側が終わればここで片付く（相手の STOP_SENDING で quiche がリセットした
  ものの片付けは 17）。
- `process_frame()` の `Frame::Stream`: 読むのをやめていたストリーム（`was_draining` の枝の中。普通のストリームは通らない）で、
  受けた STREAM で上が真になれば片付ける（ストリームを探し直す 1 回は、この枝の中だけ）。
- `process_frame()` の `Frame::ResetStream`: 受けたリセットで上が真になれば片付ける。
- `stream_shutdown(Read)`: 受け取る側が既に FIN を受けていて（STOP_SENDING を送らない）、上が真なら片付ける（この後に届く
  フレームは無い）。
- 試験: `src/tests.rs` の `b700_*`（終わり方の順ごと）と `h3::tests` の `b700_*`（`grep -rn 'B-700' src/`）。

普通に終わる要求（要求の FIN を受けた後に応答の FIN の ACK を受ける）は、足した 3 か所のどれも通らない（読むのをやめていない
ストリームの STREAM は `was_draining` の枝に入らず、RESET_STREAM を受けず、`stream_shutdown()` を呼ばない）。upstream が受けた
フレームで片付けるようになったら外す。

### 17. `src/lib.rs`・`src/stream/mod.rs`・`src/stream/send_buf.rs`: 相手が止めたストリームを、こちらの RESET_STREAM の ACK で片付ける（B-708、0.24.9-veil.5）

STOP_SENDING を受けると、quiche は送る側をリセットし（`SendBuf::stop()`。送る側はその場で「終わった」になる）、RESET_STREAM を積み、
ストリームが書けない（`is_writable()` が偽）なら書ける側の表（`writable`）に入れる（書き続けるアプリケーションに `StreamStopped`
を知らせるため）。表に入った止められたストリームは、STREAM の ACK でも RESET_STREAM の ACK でも片付けない（アプリケーションの
`stream_capacity()`・`stream_send()`・`stream_writable_next()` などが `StreamStopped` を返すときに片付ける）。FIN を書いた
ストリームは書けないので必ず表に入るが、FIN を書き終えたアプリケーション（veil・quiche の h3 の層）はそのストリームをもう見ない。
応答の FIN を書いた後、その ACK の前に相手が STOP_SENDING を送ると、ストリームは接続が終わるまで残り、相手のストリームのクレジットも
戻らなかった（そうした要求が `initial_max_streams_bidi` 件に達した接続は、新しい要求を開けない）。ブラウザが届く前の応答を取り消す
（GET の応答の FIN を書いた後の STOP_SENDING）、読むのをやめた要求（16）を相手が STOP_SENDING と RESET_STREAM で取り消す、の
どちらでも起きる。

- `process_frame()` の `Frame::StopSending`: アプリケーションが FIN を書いていた（`SendBuf::is_fin()` を `stop()` の前に読む。
  `stop()` は終わりの位置を決めるので、後では常に真）ストリームは表に入れない。アプリケーションの `Shutdown::Write` の後に届いた
  STOP_SENDING も同じ（`reset()` が終わりの位置を決めている。アプリケーションはもう書かない）。
- `recv_single()` の STREAM の ACK: 相手が止めたストリーム（`SendBuf::is_stopped()`）は片付けない（upstream は表に入ったものだけを
  除いていた）。上で表に入らなくなったストリームを、最初の STREAM の ACK が RESET_STREAM の ACK より前に片付けないため（失われた
  RESET_STREAM は、ストリームが無ければ積み直さない）。止められたストリームは、RESET_STREAM の ACK（表に入っていなければ）か、
  アプリケーションが `StreamStopped` を受ける所か、終わりを読む所（`stream_recv()`）か、受け取る側が後で終わったときの 16 の所
  （下の印があり、知らせた後）で片付く。`is_linked()` を読むためだけの
  `Arc` の複製（参照の数の増減 2 つ）を消した。
- `recv_single()` の RESET_STREAM の ACK: 片付けられないとき（受け取る側がまだ終わっていない・読めるものが残る・表に入っている）は
  `SendBuf::set_reset_acked()` で ACK を受けたことを記す（送る側に送り直すものは残らない）。
- `SendBuf::reset_acked`（既定は偽）と `is_reset_acked()`。`Stream::is_drained_and_complete()`（16）がこれを送る側の終わりとして
  受け入れる。読むのをやめたストリームで、こちらの RESET_STREAM の ACK の後に受け取る側が終わる順（相手が止めた・アプリケーションの
  `Shutdown::Write`）も、終わったときに片付く。
- `stream_capacity()`（`stream_writable()` も通る）と `stream_send()`・`stream_send_zc()`（`stream_do_send()`）: `StreamStopped` を
  返すときに片付けない（受け取る側が終わっていない・読めるものが残る）なら、表から外す（`StreamMap::unlink_stopped()`。
  `#[cold]`・`#[inline(never)]` の関数で、ストリームを引き直して `remove_writable()` を呼ぶ。`collect()` と同じく表と ID だけを取る。
  呼ぶ側の枝に書く形と `Connection` 全体を取る形は、`stream_capacity()` の保存するレジスタが増え、止められていないときの経路にも
  命令が足された。この形で `stream_capacity()` と `stream_send_zc()`（h3 の `send_body_zc()` の中）の止められていない経路は
  元のまま、`stream_send()` の経路はレジスタの移しと読み直しの 2 命令が増える。B-708 の「費用」）。表は知らせるためのもの
  なので、表に入った止められたストリーム ＝ アプリケーションにまだ知らせていないもの、になる。知らせた後は RESET_STREAM の
  ACK の枝（受け取る側が終わっていれば）か、上の印で 16 の所（受け取る側が後で終われば）が片付ける。外さなかった頃は、
  アプリケーションが見た後に読むのをやめ、相手が ACK と自分の RESET_STREAM を 1 つのパケットで返す普通の順（veil が
  書いている応答を止められたとき）で、どこも片付けなかった（パケットのフレームを先に処理し、ACK されたフレームを後で処理する
  ので、RESET_STREAM のときには印が無く、ACK のときには表に入っている）。
- `Stream::is_drained_and_complete()`: 止められた送る側は、印に加えて表に入っていない（知らせた）ときだけ終わりとみなす。この
  fork が足した片付け（16 の 3 か所。印の有る無しによらない）は、送る側が止められたことをアプリケーションにまだ知らせていない
  ストリームを片付けない（片付ければ、まだ書いているアプリケーションは `StreamStopped` の代わりに `InvalidStreamState`・`Done` を
  受ける）。そうしたストリームは、アプリケーションが次に見たとき（`StreamStopped` を返し、両方の側が終わっていれば片付ける）に
  片付く。upstream の、アプリケーションが受け取る側の終わりを読んだとき（`stream_recv()`）の片付けは変えていないので、知らせる前に
  終わりを読んだアプリケーションは、その後に `InvalidStreamState`・`Done` を受ける（upstream と v0.11.0 と同じ）。
- upstream の試験 `stop_sending_stream_ack_race` は、FIN を書いたストリームでも `writable()` が返すことを確かめていた。サーバが
  ストリームを開けたままにする形にした（書き続けるアプリケーションの競合を確かめる元の目的は保つ）。
- 試験: `src/tests.rs` の `b708_*`（止められたストリームの状態 5 つ〈知らせる前・`stream_capacity()` で知らせた・`stream_send()` で
  知らせた・`stream_writable_next()` で取り出して知らせた・FIN 済み〉× 受け取る側の終わる時 3 つ × 読むか読み捨てるかの 30 通りを、
  各段の後にアプリケーションが見る形でも回す。失われた RESET_STREAM の送り直し 4 通り、256 本、知らせた後の ACK と RESET_STREAM の
  1 つのパケット、アプリケーションの `Shutdown::Write` の ACK の後の終わり）と `b700_peer_stop_then_reset_returns_the_credit`、
  `h3::tests` の `b708_*`（`grep -rn 'B-708' src/`）。

upstream から見える違いは 2 つ: `writable()`・`stream_writable_next()` は、FIN を書いた後に止められたストリームを返さない（上の
試験の形を変えた）。一度 `StreamStopped` を返した止められたストリームも返さなくなる（upstream は片付くまで返し続け、
`stream_capacity()` も `StreamStopped` を返し続けた。ここでは、知らせた後に RESET_STREAM の ACK などで片付けば、その後は
`InvalidStreamState`・`Done`）。veil と quiche の h3 の層は 2 回目を待たない: veil は最初の `StreamStopped` で応答を終え
（`end_stream_on_send_error`・送りかけの応答の表から外す）、`reset_send_side` の `stream_capacity()` も同じ周回の中でまだ片付いて
いないストリームに `StreamStopped` を受けて戻る。h3 の層の `send_headers`・`do_send_body` は受け取る側が終わっていれば自分の項目を
消し、残る項目は片付けのときに 15 で消える。

変えずに残すもの（upstream のまま）: アプリケーションの `Shutdown::Write` のストリーム（相手が止めていない）は、STREAM の ACK で
RESET_STREAM の ACK より前に片付くことがある。アプリケーションが終わりを読んだとき（`stream_recv()`）と `StreamStopped` を返した
ときも、RESET_STREAM の ACK を待たずに片付ける。どれも、その後に失われた RESET_STREAM は送り直さない（相手の受け取る側が終わらない
だけで、こちらの状態は残らない）。

普通の要求（相手が止めない）は、STOP_SENDING の処理・RESET_STREAM の ACK の枝・`StreamStopped` を返す枝・止められた送る側の判定を
通らない。STREAM の ACK の枝は `Arc` の複製と表の印の読みが `is_stopped()` の読み 1 つに替わる。足したのは `Stream::new()` の印の
初期化だけ（veil の h3_file_3b の命令数は B-708 の「費用」）。upstream が FIN を書いた止められたストリームを表に入れなくなり、
知らせたストリームを表から外し、RESET_STREAM の ACK を受け取る側の終わりの後まで覚えるようになったら外す。

### 18. lib の試験を aws-lc で通し、CI の関門にする（B-742。試験のビルドと試験のコードだけ）

veil が使う構成（`--no-default-features --features aws-lc-sys`）の lib の試験は、upstream の期待値が BoringSSL の既定の
握手の形を前提にしているので、そのままでは 75 件が落ちる。製品のビルドは変えずに、次を足した。

- `src/tls/mod.rs`（`#[cfg(all(test, feature = "aws-lc-sys"))]` だけ）: `Context::new` で鍵共有のグループを
  `X25519:P-256:P-384` に絞る。aws-lc の既定はポスト量子のハイブリッド（X25519MLKEM768）が先頭で、ClientHello が 2 つの
  Initial に分かれる（パケットの数・番号・大きさ・握手の後の輻輳窓が期待値と合わない。62 件）。`tls::with_default_groups`
  の中で作った文脈は既定のままにする。
- `src/tests.rs`: 詰め合わせ（差分 1）に合わせた `stream_round_robin`・`stream_reprioritize` の期待値（9 件）、BBR2 の窓の
  期待値の aws-lc の枝（握手が BoringSSL より 8 バイト長い。12,307。4 件）、veil の試験
  `b742_default_groups_handshake_with_two_initials`（既定のグループのまま握手が通り、最初のフライトが Initial の 2 つ）と
  `b742_coalesced_stream_frames_follow_priority`。

回し方は `tools/release/quiche-lib-test.sh`（ルートの `Cargo.lock` を写し、試験の証明書〈`examples/` の 4 つ。秘密鍵を
含むのでリポジトリに入れない〉を upstream のパッケージから SHA-256 を照合して取り出し、このディレクトリの中から cargo を
呼ぶ）。`ci.yml` と nightly の `quiche-lib` のジョブ、`dev-check.yml` の `command=quiche-lib` が同じ台本を呼ぶ。1 件でも
落ちたら・走った試験が 0 件なら失敗にする。

### 19. `src/lib.rs`: 相手が止めたストリームの数だけを読む口（B-901、0.24.9-veil.5）

`Connection::stopped_stream_count_remote()`（`#[inline]`。読むだけ）。同じ値は `stats()` でも読めるが、`stats()` は全部の数えを写し、
パスの表を回る。veil のメインループは受けたイベントを処理する周ごとにこの値を前と比べ、増えた周だけ、応答を待っているストリームが
STOP_SENDING で止められていないかを確かめる（quiche は、アプリケーションが書くか容量を尋ねるまで `StreamStopped` を知らせない。
上流を待っている間のストリームには書く物が無い）。

## 追従手順

quiche を更新するときは、新バージョンを同じ手順でコピーし直して上記 1〜19 を再適用する
（`grep -n 'Coalesce STREAM frames when fuzzing' src/lib.rs` と `grep -rn 'veil:' src/`
で該当箇所が見つかる）。
upstream がこの挙動を既定にした場合は vendoring を撤去し `[patch.crates-io]` を消す。

- `tools/release/quiche-lib-test.sh` の版（`upstream_version`）とパッケージの SHA-256（`upstream_sha256`）を新しい版に
  書き直す。
- quiche を直したら lib の試験を回す（手元ではビルドせず `dev-check.yml` の `command=quiche-lib`）。落ちる試験を
  `#[ignore]` で黙らせない（外すなら理由を `#[ignore = "..."]` に書き、チケットを起こす）。

### 3. `src/crypto/boringssl.rs`（警告修正のみ・挙動不変）

`AES_ecb_encrypt` / `CRYPTO_chacha_20` の extern 宣言の戻り値 `-> c_void` を削除した
（C 側は `void` 戻り値。rustc の `c_void_returns` lint が警告する誤った宣言で、
path 依存になると cargo が lint を抑制しなくなるため veil のビルドに警告が出る）。
`[lints.rust]` で allow しない理由: この lint を知らない古い rustc（BSD の pkg 版など）で
`unknown lint` 警告に変わるだけになるため。呼び出し側は戻り値を使っておらず、ABI 上も
`()` と `void` は等価。

## 公開用の変更（F-238）

veil を crates.io に出すため、`[patch.crates-io]` で差し替えるのをやめ、別のパッケージとして公開する。

- `Cargo.toml`: パッケージ名 `veil-proxy-quiche`・版 `0.24.9-veil.5`（`[lib] name = "quiche"` はそのまま。veil.2 は上の 5、veil.3 は上の 6、veil.4 は上の 7、veil.5 は上の 8・9・10・11・12・13・14・15・16・17・19）。
  既定の feature を空にした（`boringssl-vendored` は取り込んでいない `deps/boringssl` を要るため）。
  `[lints]` で veil の clippy（`-D warnings`）の対象から外す。
- `rustfmt.toml`: `disable_all_formatting = true`（path 依存になり、veil の `cargo fmt` の対象に入ったため）。
- ソースの差分は上の「差分」の節のまま。

## 照合から外す勧告（F-277）

`tools/container_security/security/run_cargo_audit.sh` は、上の「由来」の名前と版（crates.io の quiche 0.24.9）を RustSec と
GitHub の勧告（GHSA）に突き合わせる。上の差分で直した勧告は版では一致し続けるので、次の行で外す（理由が無いものは書かない）。

- advisory-repo: cloudflare/quiche（quiche の勧告は RustSec に無く、GitHub の全体の勧告にも載らないものがある。B-255・B-256）
- advisory-ignore: GHSA-mh64-ph39-mrc9（差分 6 で修正済み。veil は `ffi` feature を使わない）
- advisory-ignore: GHSA-4fgf-9xrr-88gf（差分 7 で修正済み）
- advisory-ignore: GHSA-4q5x-gp38-rfp4（差分 7 で修正済み。veil は `path_event_next()` も取り出す）
