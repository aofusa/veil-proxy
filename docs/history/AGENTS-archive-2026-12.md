# AGENTS.md 旧全文（2026-12-09 時点のアーカイブ）

> これは憲章にする前の AGENTS.md の全文です。現行の憲章は [AGENTS.md](../../AGENTS.md)、現役の設計制約・不変条件・
> 作業規約は [docs/dev/](../dev/README.md) にあり、整理の前の文面を確かめるためにこのファイルを残しています。
> 個別の経緯は `docs/backlog/` の各チケットが一次資料です。内容は更新しません。

---


AI エージェントおよびコントリビュータ向けの **最小指針**。利用者向けの説明は [README.md](../../README.md) と
[docs/guide/](../guide/README.md)（日本語は [docs/guide/ja/](../guide/ja/README.md)）、フィーチャー定義は
[Cargo.toml](../../Cargo.toml) の `[features]`。各規則の背景（実測値・事故の経緯）は
[docs/history/](README.md) と `docs/backlog/` の各チケットにある。

---

## プロジェクトの事実

- クレート名 `veil`（ディレクトリ名 `veil-proxy`）。リリースバイナリは `target/release/veil`。
- **ライブラリ + バイナリ構成**。mod 宣言・公開 API は [src/lib.rs](../../src/lib.rs)、サーバ起動配線は
  [src/entry.rs](../../src/entry.rs)（`veil::run()`）、[src/main.rs](../../src/main.rs) は `veil::run()` を呼ぶだけ。
- 設定は TOML（`serde`）。全キーのリファレンスは [examples/config.toml](../../examples/config.toml)（`src/config/` と同期。設定の型は `src/config/mod.rs`）。

---

## 設計哲学

**Rust の安全性を土台に、Linux カーネル（io_uring、kTLS、seccomp、Landlock、ソケット/CBPF）とユーザー空間を
噛み合わせ、HTTP/1.1・2・3 のデータプレーンを tokio/monoio なしで高スループット化・ゼロコピー化する。
io_uring は `src/runtime/` の独自実装（libc + bytes のみ）で直接操作する。開発効率を度外視して最大限の性能を
目指し、かつ運用で効く動的設定・観測・拡張（Proxy-Wasm）まで載せる。**

変更・レビューでは個別機能だけでなく **ここに反しないか** を意識する。

---

## ホットパス絶対規則（最優先・例外なし）

データプレーン（接続受理〜リクエスト/レスポンス転送〜TLS/HTTP/2/HTTP/3/WASM〜バックエンド I/O。
1 リクエスト / 1 コネクションあたり実行される全コード）では次を守る。

- **同期処理（ブロッキング呼び出し）禁止。** I/O・待機・syscall は `src/runtime/` の非同期 API（`.await`）で行う。
  `std::net`・ブロッキング `read/write/connect`・同期 DNS・`block_on`・`std::thread::sleep`・同期ロック待ちを置かない。
  対応する io_uring オペコードが無いブロッキング処理は `src/runtime/offload.rs` の `offload()` へ退避する
  （**新規 io_uring オペコードを増やしてセキュリティサーフェスを広げない**）。WASM 等の CPU バウンド処理も協調的に yield する。
- **アロケーション禁止（性能上必要な場合を除く）。** リクエストごとの `Vec`/`String`/`HashMap`/`Box`、
  `to_vec()`/`to_string()`/ディープ `clone()`/`format!`/`collect()` を増やさない。
- **ゼロコピー徹底。** `Bytes`/`BytesMut`、`src/pool.rs` のスレッドローカルプール、`splice(2)`/`sendfile(2)` を使う。
- **リクエストごとのログを `info!` 以上で出さない**（既定レベルで毎リクエスト出力される。必要なら `debug!`）。
- **難易度や保守性を理由に妥協しない。** 満たせない設計なら設計自体をやり直す。
- 変更のたびに「これはホットパスか？」を自問する。

---

## 設計制約（現役の不変条件）

詳細な経緯は括弧内のチケットと [docs/history/AGENTS-archive-2026-10.md](AGENTS-archive-2026-10.md)。

### ランタイム・プラットフォーム

- データプレーンは tokio / monoio に依存しない（テスト・クライアント用途は別）。
- `cfg(feature)` を壊さない。`default = ["ktls", "http2", "mimalloc"]` を崩さず、無効 feature でもコンパイル可能に保つ。
  BSD 向けは `full-freebsd` / `full-openbsd` / `full-netbsd`、Windows 向け（mimalloc）・macOS 向け（システムアロケータ）は
  `full-windows` / `full-macos` という別 feature セットで表現する（F-184）。
- バックエンドは build.rs 発行の cfg で選ぶ: Linux 既定 = io_uring（`veil_rt_uring`）、`--features epoll`・BSD・macOS・
  Windows = readiness reactor（`veil_rt_reactor`、poller は `veil_poller_{epoll,kqueue,wsapoll}`）。
  **io_uring パスのロジックは reactor 追加で変えない。** 公開パス `runtime::tcp` 等はファサードで不変。
- `reactor/tcp/` にメソッドを足すときは `unix.rs` と `windows.rs` の両方に足す（B-69）。
- `cfg(unix)` は macOS で通ることを意味しない（`SOCK_NONBLOCK` 等は無い。B-81）。新しい `socket`/`accept` 系は
  `reactor/tcp/unix.rs` の `create_nonblocking_socket` の macOS 分岐を参照する。
- 非 unix でも型として存在するフィールドを見る分岐にも `cfg(unix)` が要る（F-170）。
- プラットフォーム限定関数だけが使う定数にも同じ `cfg` を付ける（`allow(dead_code)` で黙らせない）。
- FreeBSD の `aio` feature は使わない（B-63）。FreeBSD で `jemalloc` feature（tikv-jemalloc）は使わない
  （libthr の malloc フックを上書きして libc の jemalloc を壊す。compile_error 化済み。B-89）。NetBSD の `struct kevent` は型が違う（`make_kevent` の netbsd 版）。
- セキュリティ機構は `target_os` で分岐: Linux = seccomp/Landlock/CBPF、FreeBSD = capsicum（cap-mode 下の静的配信・
  証明書リロードは dirfd 相対 `openat`、背景スレッドの sleep は `server::cap_safe_sleep`。F-123/F-136）、
  OpenBSD = pledge/unveil、NetBSD = chroot + 特権降格のみ（F-140）、macOS = Seatbelt。非対象 OS のキーは警告して無視。
- WASM: OpenBSD は Pulley + OnDemand + `MAP_STACK` スタック（B-52）。NetBSD 全アーキ・FreeBSD/OpenBSD aarch64 は
  vendoring 版 wasmtime（`third_party/wasmtime`）をターゲット別依存で選び常に Pulley（B-55）。NetBSD は `paxctl +m` が必要（B-60）。

### TLS・暗号

- rustls プロバイダ: OpenBSD/NetBSD = `ring`、それ以外 = `aws_lc_rs`（`src/tls_provider.rs` と Cargo.toml を一致させる）。
- quiche（http3）: **Linux のみ** `aws-lc-sys` 共有（memfd 経路）、他 OS は `boringssl-boring-crate` + `boring = "4.3"`。
  Linux の quiche は BoringSSL の FFI を aws-lc-sys の Rust のバインディング経由で呼ぶ（`veil-proxy-quiche` の `aws-lc-sys`
  feature、`third_party/quiche/src/veil_ffi.rs`。接頭辞の有無を問わない。F-243）。利用者に `[env]` を要求しない。
  **Linux に `boring` を依存させない**（重複シンボル）。`AWS_LC_SYS_NO_PREFIX_<triple>` は
  [.cargo/config.toml](../../.cargo/config.toml) の `[env]` 1 箇所のみで設定する（Dockerfile 等で設定しない。B-47）。
- HTTP/3: `quiche` は本番データプレーン専用、テスト・計測ツールは `quinn` + `h3`。
- rustls の暗号文は `src/tls_writev.rs` の `flush_tls_writev` で `writev(2)` へ直接渡す（中間 `Vec` 禁止。F-150）。
- rustls の受信は **`read_tls` ごとに平文を排出する**（受信平文 16KB 上限超過でエラーになる。B-86）。
- `Read`/`Write` ラッパ型は `read_vectored`/`write_vectored` を必ず委譲する（F-170）。
- FreeBSD の software kTLS は既定で使わない（F-155）。

### HTTP/2・HTTP/3・静的配信・プロキシ

- HTTP/3 メインループはダーティ接続集合でイベント駆動（全接続スイープ禁止）。仕事をした接続はダーティのまま再投入し、
  ダーティが残る間は sleep 0（B-12 / F-151）。起床通知はコアレッシングする（F-161）。ただし本文を一部だけ送れた
  （送れる量を使い切った）だけの進捗は再投入しない（続きは ACK・タイマーで再びダーティになる。F-240）。
- QUIC の輻輳制御の既定は cubic（veil は pacing の送出時刻を守らずに送るので、BBR は受け手で捨てられて再送が増える。F-240）。
- QUIC のパケット番号を飛ばす（楽観的 ACK の検出）のは、輻輳窓が最後に確かめた窓（確かめるまでの間の最小の窓）の 2 倍に達したときだけ
  （`[http3] skip_packet_numbers = "on_growth"`。飛ばした番号は ngtcp2 系のクライアントの記録に穴として残り、パケットごとに探される。F-306）。
- HTTP/3 の 1 イテレーションのデータグラム数は `[http3] mmsg_batch_size`（io_uring）/ `recv_drain_max`（reactor）で
  決まる最重要チューニング項目。定数でハードコードし直さない（F-151/F-152）。
- io_uring の HTTP/3 の受信で、空のソケットに並べて待つ RECVMSG は 1 本だけにする。溜まった分は `MSG_DONTWAIT` の RECVMSG で
  掻き出す（RECVMSG の内部 poll の待ちは排他でないので、並べた全部がデータグラム 1 つごとに起こされ、1 本以外は空振りして積み直す。
  起こす費用はデータグラムを送った側の CPU が払う。F-311）。
- HTTP/3 のワーカーの UDP ソケット（SO_REUSEPORT のグループ）の数は、接続がある間は変えない。UDP は受信のたびにグループの
  ソケットの数で振り分け先を決めるので、数が変わると続いている接続のパケットが別のワーカーへ届いて捨てられる。起動では全部
  bind した後に溜まったデータグラムを読み捨て（`discard_pending_datagrams`。B-523）、停止では全ワーカーの接続が無くなるまで
  どのワーカーも主ループを抜けない（`DrainTicket`。数を書き換えるのは停止中だけ。B-524）。
- HTTP/3 のストリーミング経路で本文途中のエラーは fin ではなくストリームリセットにする（切り詰めを成功に見せない。B-86）。
- HTTP/3 の送信は GSO が既定（`gso_gro_enabled = true`）。ソケット単位の `UDP_SEGMENT` は 0 のままにし、束のセグメント長は
  cmsg で渡す（ソケットに値を置くと cmsg の無い単発の送信まで分割され、経路 MTU の探索が壊れる。B-361）。カーネルが束を
  `EIO`・`EINVAL` で拒んだらそのソケットの GSO を下ろして 1 パケットずつ送り直す（F-305）。応答の最後の短いパケットは
  同じ束の最後のセグメントに入れる（短いパケットの前で束を切ると応答ごとにデータグラムが 1 つ増える。F-309）。計測の nginx も `quic_gso on`。
- HTTP/3 のストリーミングの要求は、見出しと同じ束で届いた本文も取り込む時点で本文の上限を検査する（`take_first_body`。
  pump の `recv_body` の後だけで見ると `Content-Length` の無い要求が上限を素通りする。B-362）。
- HTTP/3 の応答本文は `ZcFactory`（`Bytes`）で quiche へコピーせず渡す（`send_h3_body` → `send_body_zc`）。vendoring の quiche の
  `send_body_zc` は送る分に切ったバッファを渡す（全長を渡すと偽の STREAM_DATA_BLOCKED を送り ngtcp2 が FINAL_SIZE_ERROR で
  切断する。E2E の HTTP/3 クライアントは quinn で素通りするので、送出を変えたら h2load でも確かめる）。quiche の
  `set_time_hint` は受信の束・1 接続の送出の束を処理する間だけ `Some` にし、終わったら必ず `None` に戻す（v0.8.0）。
- HTTP/3 のバッファ経路（静的配信・gRPC・Wasm・`buffering = full` 等）の要求は、メインループで await しない。
  ワーカーの `FuturesUnordered` に置いて作成直後に 1 回 poll し、応答は `ProxyStream` のチャネルで返す。
  別タスクとして spawn すると `yield_now` まで走らず応答が 1 イテレーション遅れる（3B で −12%。B-97）。
- 上流 HTTP/2（h2c・ALPN で h2 を選んだ HTTPS）は `http2::upstream_mux` の多重化接続だけを使う（接続ごとに
  1 アクター、接続・ストリーム両方のフロー制御。F-174/B-106）。HTTP/1.1 のクライアントは `http2 = "on"` の
  ときだけ使う（`"auto"` で使うと 3B −12%・54KB −13.5%。F-175）。
- 上流のホスト名解決は `runtime::dns::resolve`（offload + キャッシュ）。`ToSocketAddrs` は clippy で禁止
  （起動時・専用スレッド・offload 内だけ理由付き allow。B-107）。
- レートリミットはプロセス共有のアトミック表で `(ルート, IP)` ごとに数える（thread_local に戻さない。B-31）。
- HTTP/3 のサーバ接続 ID はクライアントの元 DCID から HMAC で決定的に導出する（乱数にすると Initial の再送・
  複数パケットの ClientHello が届くたびに別接続を `accept` する。B-94）。
- HTTP/3 の TLS のセッションの時刻は戻らない壁時計（`h3_session_clock`。進み方は壁時計のまま、戻った分だけ止まる。
  `Instant` の経過で数えない）から取る（AWS-LC は発行の秒が今より先のチケットを捨てるので、壁時計が戻るホスト
  〈NTP の step・VM の時刻同期・WSL2〉で再開と 0-RTT が落ちていた。B-526）。
- BSD は上限を超える `SO_RCVBUF`/`SO_SNDBUF` を `ENOBUFS` で拒否して既定値のまま残す（Linux は黙って切り詰める）。
  失敗を無視せず通る最大値まで下げる（B-95）。負荷ツール側のソケットも同じ（取りこぼしがサーバの PTO として計測に乗る）。
- 同じタスク内で複数の I/O Future を同時に待つとき `futures::join!` を使わない。片方の起床で全員を poll するため
  reactor では起床していない側が `read(2)`/`poll(2)` を空打ちする（`FuturesUnordered` を使う。F-173）。
- quiche は `third_party/quiche` の vendoring 版を `[patch.crates-io]` で使う。主な差分は「複数ストリームの STREAM フレームを
  1 パケットへ詰める」1 行（upstream は fuzzing 時のみ。外すと小応答が 1 リクエスト 1 パケットに戻る。F-172）。
  `crate-type` は `["lib"]` だけにする（cdylib を戻すと cargo-zigbuild の macOS クロスビルドがリンクで失敗する。F-184）。
- 静的配信のパス解決に `canonicalize()` を使わない（dirfd 相対 `openat2`/`O_RESOLVE_BENEATH`。`openat2` は seccomp 許可必須。F-153）。
  絶対シンボリックリンクは Linux=`EXDEV`・FreeBSD=`ENOTCAPABLE` で拒否されるので、その場合だけ従来経路で再判定する（B-89）。
- FreeBSD の静的配信はヘッダも `sendfile(2)` の `sf_hdtr` で 1 syscall（平文 HTTP/1.1 のみ。TLS 経路に通すと平文漏洩。F-155）。
- HTTP/2・HTTP/3 の静的配信は `static_file_cache` と `open_file_cache` をセットで有効にして初めて offload ゼロになる（F-157）。
- Linux の静的配信の open・`statx`・読み取りは、カーネルのキャッシュで済むときだけワーカーの上で行う（`openat2` の
  `RESOLVE_CACHED`・`preadv2(RWF_NOWAIT)`。`EAGAIN`・非対応はその場で offload へ回す。ブロックし得る形で呼ばない。F-304）。
- FreeBSD の平文 h2c は、静的コンテンツキャッシュの本体（共有メモリ。`cache::shm`）の DATA を `sendfile(2)` + `sf_hdtr`
  で送る（`Http2Connection::enable_zero_copy` は平文の h2c のリスナーだけで呼ぶ。TLS で呼ぶと平文漏洩。F-240）。
- HTTP/1.1 のパイプラインで次の要求のヘッダが届いている間は、応答を `write_or_hold` でストリームに溜め、次の要求の無い要求の
  応答と一緒に 1 回で送る（F-322）。ソケットへ直接書く経路（`sendfile`・`splice`・トンネル等）を足すときは、その前に `flush_held` を
  呼ぶ（ストリームの読み書きは溜めた分を先に送るが、fd を直接使う経路は送らない）。
- HTTP/2 の要求は、HEADERS の直後に END_STREAM 付き DATA の全量が読み取りバッファに見えていれば溜める経路で起動する（本文の
  チャネル・中継のタスクが消える。見るだけで読み進めない。分割して届いたら従来のストリーミング。F-298）。トレーラは `write_buf` に積む
  （別に `write_all` すると応答ごとに `send(2)` が 2 本になる。B-333）。
- HTTP/2 のストリームはプールのスロットの中で作ってその場で 1 回 poll する（`spawn_inline_with`。両バックエンド。全部 spawn してから実行すると
  future の状態がキャッシュから落ちて、命令数は同じでサイクルが倍になる。F-158/F-300）。
- io_uring の TCP・splice の Future は SQE を積むだけで、提出は実行器の park の `submit_and_wait` がまとめて行う（`submit_sqes()` を Future で呼ばない。
  操作ごとの提出は HTTP/1.1 で −40%）。カーネルは提出のときに fd を解決するので、未提出の SQE は生きている Future のものだけにする。実行中の
  Future の drop は必ず `detach_op` を通す（`submit_cancel` が SQ を流すので fd が閉じられる前にカーネルへ渡る。流せなかった SQE は fd を -1 へ書き換える。B-337）。Future を stream より長く生かさない。
  周回の途中の提出（`SUBMIT_INTERVAL`）は保険で、小さくすると遅くなる。UDP は束にして即時に提出する。リングは `COOP_TASKRUN` で作る（古いカーネルは付けずに作り直す。F-300）。
  複数のタスクが同じ eventfd を POLL_ADD で待つ経路（`offload`）は、周回の最初の待機者だけが SQ を流してから読み捨てる（まだ SQ にいる POLL_ADD のシグナルを捨てると次の完了まで眠る。待機者ごとに流すと 1 要求に syscall が 1 本増える。B-354）。
- io_uring で I/O ごとにカーネルタイマーを張らない。`runtime::uring::timer` はユーザ空間の最小ヒープで、
  カーネルの `IORING_OP_TIMEOUT` は park 直前に 1 本だけ（B-72）。キャンセル済みエントリは生存数に対して
  増えすぎたら圧縮する（遅延パージだけだとヒープが「要求レート × タイムアウト」まで膨らむ。reactor も同じ。B-117）。
- プロキシ応答の中間バッファをリクエストごとに確保しない。ヘッダ解析回数を増やさない（B-72 第 2 弾）。
- HTTP/2 レスポンスヘッダは `Vec<(Bytes, Bytes)>`（F-165）。per-stream 固定費は接続あたり 1 回で済まないか先に考える（F-162）。
- ルート単位の派生値は設定ロード時に `Route` の `#[serde(skip)]` フィールドへ解決する（F-148/F-159、B-64）。共有の `Arc`・`Bytes` の
  複製・破棄もコア間の書き込みになるので、要求ごとのルートの値は `upstream::select_route` が返すワーカーの表（`RouteMatch`）から借りる
  （`config::load_backend` を呼ぶのは表を作るときだけ。トラフィック制御が要求ごとに選んだ `Backend` だけが `RouteMatch::Owned`。F-321）。
- `CURRENT_CONFIG.load()` は 1 回で 100 命令を超える。HTTP/1.1 の要求処理では 1 回だけ読み、`resolve_route_in` へ渡す。
  「機能が有効か」だけを見る値は、設定を保存する箇所の隣で静的な値へ写す（`set_access_log_enabled` 等。F-297）。
- arc_swap の Guard（`CURRENT_CONFIG.load()` 等）を `.await` をまたいで持たない。速いスロットはスレッドに 8 個で、埋まると以後の
  読み取りが全部、全ワーカー共有の参照カウントへの加算・減算になる（接続の間持つと 1 ワーカー 8 接続で埋まる）。値を取り出して区画で
  区切る（`drop()` では足りない。clippy の `await_holding_invalid_type` が検出する）。Proxy-Wasm の各フェーズは要求の並びのエンジン
  （`WasmModules::engine()`）を使い、設定を読み直さない（B-501）。
- 要求ごとの `async fn` で `await` をまたぐ局所変数はフューチャの状態になり、接続ごとの冷たいメモリに載る。ヘッダ解析の作業用配列の
  ような大きなものは同期関数へ切り出す（`proxy::h1::parse_request_head`）。`handle_api_handler` の `Box::pin` は外さない
  （ワーカーの中で温かいブロックを回せる。外すと命令数は減るがサイクルが増える。F-297）。
- UDS バックエンドの接続先表記は `ProxyTarget::conn_addr()` が唯一の入口（TCP では従来の `host:port` と 1 バイトも
  変えない）。同期プローブは `upstream::connect_probe`（F-170）。
- 上流のプール接続が応答の前に切れていたら、本文受信済みの冪等な要求だけ新しい接続で 1 回再送する（F-177）。
  POST 等は再送しない。再送用の複製は要求バッファのプールから取る（`clone()` しない）。
- 上流のプール接続はアイドル 1ms 以上のものだけ `MSG_PEEK` で生存確認して取り出す（B-93）。閾値を外して毎回確認すると
  プロキシ要求ごとに syscall が 1 本増える。平文は未読データも破棄、TLS は破棄しない（NewSessionTicket が残り得る）。
- HTTP/1.1 で応答の後に閉じるときは、上流の応答ヘッダを流す経路でも `Connection: close` にする（`compress::set_h1_close`。
  閉じるかどうかを応答ヘッダを作る箇所まで渡す。付けないとクライアントは閉じられる接続で次の要求を送る。B-360）。

### reactor 固有

- epoll はレベルトリガで、待機のある方向だけを武装したまま使う（`EPOLLET` は使わない。B-75/F-297）。`ReadableFd` は起床後も確認用の
  `poll(2)` を省略しない（HTTP/2 の select で偽の Ready は読み取りの待ちに化ける）。fd は閉じる前に `unregister` し、番号の再利用は
  `forget_stale_fd` で古い記録を消す。タスクは 1 回の poll で I/O を `COOP_BUDGET` までしか進めず（インラインの初回 poll は別の予算。分け合うと束の途中のストリームが落ちる）、実行器は `EVENT_INTERVAL` ごとに
  poller を見る（速い相手の接続が他を飢えさせない。B-332）。kqueue の readiness ヒントは維持し、ヒントが無いときの `poll(2)` フォールバックを消さない（F-141）。
- fd ごとの待機者は `WakerSlot`（F-166）。
- `block_on` は poller を作り直し、タスクは `block_on` をまたいで残らない。fd 表も一緒に空にする（`reset_fd_table`。「武装済み」の
  記録が残ると `epoll_ctl` を呼ばずに永久に待つ。F-297）。
- 実行器の poller の待ち時間はタイマーまでの時間を切り捨てない（kqueue はナノ秒、epoll・WSAPoll はミリ秒へ切り上げ。
  切り捨てると 1ms 未満の先のタイマーで空回りする。B-152）。
- Windows の WSAPoll はローカル `shutdown` を通知しないので、`shutdown` 時に読み取り待機者を起こす（B-88）。

### リスナー・ワーカー

- リスナーは必ず `server::create_listener`（UDS は `server::bind_unix_listener`）経由で作る（F-156/F-164）。
- INET のリスナー（HTTP の TCP・HTTP/3 の UDP・`[[l4]]` の TCP と UDP）は、特権の降格の前に起動のスレッドがワーカーの順に
  bind し、ワーカーへ渡す（`listener_workers::bind_tcp_workers`・`bind_http3_sockets`・`l4::server::bind_l4_listeners`。降格の後に
  bind すると 1024 未満を開けない）。bind の失敗は起動の失敗（終了コード 1）にし、残りのリスナーだけで動かさない。新しい種類の
  リスナーも同じ段で bind する。UDS だけは降格の後に bind する（ソケットのファイルの持ち主を降格先にする。B-507）。
- accept のループは停止の確認の区切り（`timeout`）で `Accept` を落とさない（ループの前に作って区切りをまたいで持ち越し、受理が
  終わったときだけ次を作る）。io_uring の `Accept` は落とすと取り消され、行き違ってカーネルが受理した接続を後始末が閉じる（B-475）。
- 1 件受理したら、溜まった分を `accept_batch`（非ブロッキングの `accept4` を `EAGAIN` まで、合わせて 32 件）で同じ周回に受理する
  （両バックエンド。io_uring の `Accept` は実行器の 1 周回に 1 件しか終わらず、接続の集約が一度に寄せた 1024 接続の受理が忙しい
  ワーカーで約 5 秒遅れていた。F-155/B-497）。
- 接続の集約（`[performance] concentrate_connections`。Linux の TCP）は、制御スレッドが SO_REUSEPORT のグループの CBPF を
  差し替えて新しい接続を先頭の N 本へ振り分ける。リスナーは起動のスレッドがワーカーの順に bind して渡す（グループの添字と
  ワーカーの順を一致させる）。
  ホットパスに足すのは Relaxed の加算（park の前後・応答・接続の数）と、動かす接続の `take_shed` だけ。N は測って決める
  （使用率だけで決めない。上流を待つ中継は使用率が上がらない）。負荷が変わったら失敗の待ちを捨てる（F-303）。
- ワーカーを増やすときは共有すべき状態（LB 状態・接続数カウンタ・ヘルスチェッカー）をリスナーにつき 1 個にする（F-156）。
- ワーカーは既定で CPU に固定しない（`[performance] cpu_affinity = "cores"` で固定。CPU を分け合う配置では固定しない方が
  HTTP/2・HTTP/3 で 5〜13% 速く、固定すると同じ機械の複数のインスタンスが全部先頭のコアに載る。専有の配置では差は 6% 以内。F-310）。
- `[server].listen` は TLS 専用（平文は受けない）。平文 HTTP/1.1・h2c の計測・テストは `[server].listen_cleartext` に
  `enable_secure_redirect = false` を付けて使う（既定の `true` は https への 301 だけを返す。F-163/B-80/F-200）。
- `SO_ATTACH_REUSEPORT_CBPF` は classic BPF。使えるのは ancillary ロードのみ（B-76）。
- WASM の gRPC 呼び出しは専用スレッドで駆動する（tick スレッドへ戻さない。F-139）。
- 乱数生成器の最初の利用は、起動のスレッドが待ち受けを bind する前に済ませる（`tls_provider::warm_up_rng`）。AWS-LC は
  プロセスで最初に乱数を引くときに CPU のジッタから種を集め、空いた機械で約 150ms・混んだ機械で 1 秒掛かる。ワーカーで
  起きると、その間イベントループが止まる（`session_resumption = "off"` の最初の TLS ハンドシェイクで起きていた。B-525）。
- キープアライブ待ちの接続は読み取りバッファを持たない（readiness を待ってから借りる）。mimalloc の
  `arena_eager_commit` は `main` 前（`.init_array`）で 0 にする（実行時に設定すると最初のアリーナに効かない。B-101）。
- 終了シグナルは unix では signal-hook で SIGINT / SIGTERM を受ける（ctrlc は termination feature 無しでは SIGTERM を
  捕まえず、有効にすると SIGHUP＝リロードも終了になる。B-115）。
- キープアライブで次の要求を待つ間（HTTP/1.1 の蓄積が空・HTTP/2 のストリームが無いとき）だけ
  `runtime::time::timeout_idle(.., true, ..)` を使う。graceful shutdown は `expire_idle_timeouts` でその待ちだけを
  満了させて閉じる（要求ごとの登録やフラグ監視を足さない。`Sleep` を `select!` に直接渡さず `fuse()` で包む。F-187）。
  HTTP/2 の接続アイドルタイムアウトもこの待ち（B-119）。HTTP/3 は停止中もメインループを回して GOAWAY → 処理中の要求が
  無くなった接続から CONNECTION_CLOSE（F-187）。
- ワーカースレッドは `runtime::block_on` を抜けた直後に `runtime::shutdown_thread()` を呼ぶ（残った接続タスクが
  スレッドローカルの破棄中に drop されると破棄済みの op テーブルに触れて abort する。B-118）。
- 動的設定は ArcSwap とリロード経路の不変条件を維持する。`unsafe` は最小限で、拡大時は不変条件をコメントで明示する。

### アロケータ・メモリ（F-183）

- アロケータ feature（`veil-alloc`・`mimalloc`・`jemalloc`・`system-allocator`）は排他的に 1 つ選ぶ。`full*` の
  feature セットに複数入れない（default の mimalloc と重なったときの優先順は veil-alloc > mimalloc > jemalloc）。
- unix の `full` / `full-container` のグローバルアロケータは `src/veil_alloc/`（`veil-alloc`、build.rs の
  `veil_alloc_active`）。高速パス（`heap::alloc` / `heap::free`）にロック・アトミック・分岐を増やさない。
  確保と解放の分類は `Layout` だけで決める（`classify` を両側で共有。ブロックヘッダや表を足さない）。
- アロケータ内の `thread_local!` は const 初期化かつ Drop 無しに限る（デストラクタ登録がアロケーションする）。
  スレッド終了は pthread キーのデストラクタで検出し、ヒープは解放せず次のスレッドへ引き継ぐ。
- アロケータの空き領域の返却はワーカーのアイドル点（accept の 1 秒タイムアウト・HTTP/3 のタイムアウト）の
  `alloc_tune::idle_tick` だけから行う（要求ごとの経路から呼ばない）。mimalloc は `mi_collect`、FreeBSD の
  libc jemalloc は `arena.<all>.decay`。
- mimalloc の起動時オプションは `.init_array` で設定し、公開されていない列挙値の添字は読み戻すテストで固定する。
  FreeBSD の libc jemalloc は `malloc_conf` シンボルで `retain:false`（FreeBSD の `madvise` は RSS を下げない）。
- ftlog の有界チャネルは全スロットを起動時に確保・常駐させる（`[logging] channel_size` の既定を増やさない）。
- TLS のセッション再開（`[tls] session_resumption`）のチケット鍵・キャッシュはプロセス共有（証明書リロードで
  作り直さない）。
- アロケータ・メモリの変更は `tools/perf/alloc_ab.sh`（BSD は `tools/perf/bsd/alloc_ab_bsd.sh`）で交互 A/B し、
  RSS の推移と `*_cpu_us_per_req` も見る。長時間の安定性は `alloc_soak.sh` の後半の傾きで判断する。
  リークは `leak_check.sh`（`alloc-stats` ビルドの生存ヒープ `veil_alloc_live_bytes`・fd・スレッド数を、接続チャーン・
  異常切断・リロードの反復ごとに採って傾きを見る。F-185）。

### API ライブラリ・制御プレーン（F-188〜F-196・F-04・F-05）

- ライブラリ用コード（`src/api/`、`handler`・`macro`・`openapi`・`tokio-compat`・`tokio-compat-bridge`・`l4-handler`・`grpc-handler`・`api-core`・`api`）は
  default・`full*` に入れない。本体側への追加は `cfg(feature = "handler")` の分岐だけにする（`tests/api/library_e2e.sh nonregression`
  が full バイナリに `veil::api`・inventory・async-graphql・tokio・pyo3 が無いことを検査する）。`handler` 時は `#[global_allocator]` を定義しない。
- ライブラリの設定は `config_override::apply_to_toml_str` のフックで合成する（既定 < ファイル < VDS < 環境変数 < インライン < ビルダ、
  ルート注入・具体性ソート・衝突検査）。リクエスト時にレジストリを引かない（`Backend::Handler` に解決済みの `Arc`）。
- ハンドラ・tokio の完了は `runtime::offload::await_completion`（結果スロット + 通知 fd）で受ける。スレッド越しに Waker を呼ばない。
  ブロッキングなハンドラ（同期 fn・C・Python）はハンドラ専用プール（`offload_handler`）で動かし、FS 用プールを使わない。
- 完了の受け口はワーカーごとに 1 つ（`offload::Inbox`）。通知 fd を叩くのは前回の取り出しの後の最初の 1 件だけで、常駐の 1 タスクが
  積まれた分の Waker を呼ぶ。`offload` の通知 fd と分ける（`offload` の待機はシグナルを読み捨てる）。`WakeFlag` を待てるのは 1 タスクだけ。
  常駐タスクの「動いている」印を下ろす guard は `async` の外で作る（一度も poll されずに捨てられると中の guard は作られない。F-299）。
- Python のハンドラは `crates/veil-python/src/lane.rs` のスレッドで動かす。走者 1 本が GIL を握ったまま続けて処理し、控え 1 本が GIL を
  待ち、残りは眠る（全スレッドに GIL を奪い合わせない）。状態のロックを握ったまま GIL を待たない。スレッド状態は残したままにして
  （要求ごとの作り直しは `mmap`・`munmap` を伴う。B-334）、要求は毎回新しい `contextvars.Context` で呼ぶ（F-299）。
- 応答の br は本文の全量を 1 回で渡す（`compress_stream`）。`BrotliCompress` は 8 MiB のリングバッファを `mmap` する（B-331）。
  ライブラリの既定の順は gzip → br（既定の品質で gzip の方が速くて同じ大きさ。F-296）。
- VDS・ACME の通信は専用スレッドの `ctrl_http`（ブロッキング）で行い、データプレーンに触れない。ACME の HTTP-01 は専用リスナー。
- crates/（veil-macros・veil-capi・veil-python）はワークスペースメンバー。Dockerfile の cacher 段と `.dockerignore` に `crates/`・`benches/` が要る。
- Kubernetes の Service に `appProtocol` を付けない（Linkerd は `http` を HTTP/1.1 固定と解釈し h2c が壊れる。F-196）。

### 配布（F-247〜F-256）

- 設定ファイルは `-c` → 環境変数 `VEIL_CONFIG` → 既定のパス（`config::default_config_path`。ビルド時の
  `VEIL_DEFAULT_CONFIG_PATH`、Windows は `%ProgramData%\veil\config.toml`）で決める。**設定を内蔵しない**（無ければ止まる）。
- 既定の設定とページの正本は `packaging/defaults/`（`tools/release/render-defaults.sh` が入手経路ごとに作る）。
  `packaging/container/config.toml` は生成物（`render-defaults.sh --check` が一致を確かめる）。各パッケージは既定の設定と
  ページを OS の場所に置き、上げても利用者の設定を上書きしない。バイナリだけの入手経路は設定を入れない（文書に書く）。
- 公開は GitHub Release の **draft** まで（`release.yml`）。本文は `docs/releases/v<版>.md`（git で管理。無ければ止まる）。
  ページの公開は人が行い、その契機で `release-downstream.yml` が下流の配布先を更新する。

### プロトコル準拠・サンドボックス

- HTTP/3 のリクエストは `h3_check_field_section` で RFC 9114 §4.3.1 を検査する（quiche の h3 層は検査しない。B-100）。
  vendoring 版 quiche の差分（STREAM 詰め合わせ・予約ビット検査・rlib のみ・パケット番号を飛ばす頻度・片付けたストリームの ID を範囲で持つ・セッションの時計）は `third_party/quiche/README.veil.md`。
- 不正なプリフェースや拒否する接続は、未読データを残して close しない（RST になり相手は GOAWAY を読めない）。
  送信側を閉じて上限付きで読み捨ててから閉じる（B-102）。
- 平文のリスナーの判別は、要求行の形（メソッドのトークン SP 要求先 SP `HTTP/1.`）に見えている分が合うものだけを HTTP/1.1 とし、
  それ以外は h2c の不正なプリフェースとして GOAWAY(PROTOCOL_ERROR) で閉じる（トークン + SP だけで決めると h2spec 3.5/2 に 400 を返す。B-503）。
- seccomp の `ALLOWED_SYSCALLS` に syscall を足すときは番号を `libc::SYS_*` で確かめ、
  `test_allowed_syscalls_match_libc_numbers` にも足す（コメントと番号のずれで x86_64 の prctl が拒否されていた。B-103）。
- Landlock は、掛けたスレッドと、その後にそのスレッドが作るスレッドにしか掛からない（seccomp は TSYNC で全スレッド）。外からの
  入力を読むスレッド（ACME の HTTP-01 の応答）は、サンドボックスの後に起動のスレッドが作る。先に作るスレッドのうちファイルを
  使わないもの（ヘルスチェック・Proxy-Wasm の tick・gRPC・エポック）と offload の FS のプール（誰が先に作るか決まらない）は、
  `security::landlock_restrict_current_thread` を自分に掛ける。外に残すスレッドは `docs/guide/security.md` の表に書く（B-219/B-514）。
- FreeBSD capability mode 下の上流接続は `connect_broker`（サンドボックス外の子プロセス）経由。本体が渡すのは
  起動時に確定した許可リストの **添字だけ**（アドレス・ホスト名・パスの文字列を受け付けるプロトコルにしない）。
  新しい接続経路を足すときは reactor の `connect*` か `connect_broker::connect_std_*` を通す（F-182）。
- container_security の判定は「本当に走ったか」を見る。h3spec の打ち切り・testssl の常時スキップ・サニタイザの
  起動失敗・h2spec の full の失敗（B-503）を ok と報告していた（B-100〜B-103 はすべてハーネスを直して初めて見つかった）。LeakSanitizer は
  終了時にしか走らず、veil の seccomp・Landlock・特権降格があると ptrace できずに落ちる（B-116）。
- 脆弱性の検査（grype・Trivy・cargo-audit・cargo-deny）は、直す版の無いもの・保守終了・yanked も失敗にする
  （`only-fixed`・`--ignore-unfixed` を戻さない）。直せないものは土台のイメージや依存を替えて取り除き、やむを得ず残すときは
  理由付きの ignore にする。cargo-audit はリポジトリ内の全 Cargo.lock を見る（B-158）。

---

## 計測の原則（[docs/perf/README.md](../perf/README.md)・[tools/perf/README.md](../../tools/perf/README.md)）

- 性能改善は**交互 A/B** で確認する（時間をまたいだ比較は無意味）。両バックエンド・複数サイズ（3B と 54KB）で測る。
- 比較対象と**同じ条件**で測る（nginx 側にも `open_file_cache`、kTLS は両方オフ等）。キャッシュの有効化条件を満たす構成で測る。
- 蓄積するコストは定常状態で測る（`READ_TIMEOUT` を超える持続負荷の後）。allocs/req の削減とスループット改善は別の主張。
- ベースラインは `git worktree` で対象コミットを取り出してビルドする（`docker build` は作業ツリーをコピーする）。
- errors 列が跳ねている行はスループットより先に見る（0 rps は「測れていない」可能性）。
- 速さの判定はサイクルと rps で行う。命令数は下がっても速くなるとは限らない（F-297）。フューチャの大きさを出す一時的なパッチを入れた
  ビルドは計測に使わない（要求ごとに +3,900 サイクルになった）。
- ビルドごとのコードの配置だけで JSON の行が 15% 動く（命令数は同じでフロントエンドの停止・分岐予測ミスが増える）。小さな変更の効果は、
  環境変数で切り替えられる一時的なビルドを 1 つ作り、同じバイナリの中で比べる（`api_ab.py --base-env`。B-339）。
- ループバックではサーバの `send(2)` が相手の受信と起床の費用を払う。負荷ツールが回り続ける（`epoll_wait(0)`）とこの費用が消えて
  サーバのシステム時間が半分になるので、固定レートは次の予定まで眠り、全接続を順に使う（`tools/perf/veil-load`。F-295）。
- `[profile.release]` は cargo 既定のまま。配布は `[profile.dist]`（fat LTO）。`panic = "abort"` は禁止（F-147）。

---

## 行動指針

1. 設計哲学・ホットパス規則・設計制約に整合するか確認する。
2. 触るコードの `cfg(feature)`・エラーハンドリング・ftlog・serde 設定型を先に読む。
3. 外部契約（設定キー・CLI・メトリクス名・プロトコル範囲）を変えたら同じ PR で `docs/guide/`（英日）と
   `examples/config.toml` を更新する。README は概要・Quickstart の範囲でのみ更新する。
4. 大きなロジックは専用モジュールへ。`entry.rs` は配線中心。
5. 挙動変更には単体 / 統合 / E2E のいずれかを追加・更新し、`cargo test` で実証する。
6. AI 成果物・調査メモ・ログは **`docs/artifacts/` にのみ** 置く。

## コーディング規約

- 既存に合わせる（多くは日本語のコメント）。英語への統一リファクタはしない。
- ただし利用者に見える文字列（ログ・エラー・panic・`expect` の文、rustdoc、Python の docstring）は英語で書き、
  チケット番号を入れない（番号はすぐ上の `//`・`#` のコメントへ。`tools/lint/check-messages.py`・`tools/release/check-docs.sh`。F-241/F-242）。
- `cargo fmt`、`cargo clippy`。`#[allow(clippy::…)]` を論拠なく増やさない。**`allow(dead_code)` は禁止**。
- [clippy.toml](../../clippy.toml) の `disallowed-methods` がホットパスのブロッキングを検出する。正当な利用（offload 閉包内・
  専用スレッド・起動/リロード・テスト）は理由コメント付きの個別 `#[allow(clippy::disallowed_methods)]` で明示する。
- 依存追加は慎重に。`ftlog` のレベル・頻度は既存に揃える。

## 作業フロー

- 1 タスク = 小粒度（1 PR 1 目的）。feature 変更時は `--no-default-features` と関連 feature の組み合わせで確認する。
- バックログ: 機能は `docs/backlog/features/`、バグは `docs/backlog/bugs/`（1 件 1 md）。追加・ステータス変更時は
  **必ず同じ変更で [docs/backlog/backlog.md](../backlog/backlog.md) も更新する**。

## 禁止事項

- 依頼範囲外のドライブバイリファクタ、無関係ファイルの変更。
- ドキュメントを更新せず挙動・設定だけ変えること。
- 重い依存をデフォルト必須にすること。default を target 別に変えようとすること。
- 検証なしの `unsafe` 拡大、安易な `#[ignore]`（やむを得ない場合は理由を文書化）。
- `docs/artifacts/` 以外への AI 専用成果物の散乱。

---

## ビルド・テスト

```bash
cargo build --features full                                        # フル機能
cargo test --lib --bins --test integration_tests --features full   # 単体 + 統合（--lib を忘れると単体 0 件）
./tests/e2e_setup.sh test                                          # E2E（自動セットアップ・クリーンアップ）
VEIL_E2E_FEATURES="full,epoll" ./tests/e2e_setup.sh test           # reactor の E2E
cargo test --test standalone_e2e --features full                   # 自己完結型 E2E（プロセス単位。full,epoll でも回す）
```

- CI（`ci.yml`）は E2E の類を回さない。E2E・自己完結型 E2E・ライブラリの E2E（`tests/api/library_e2e.sh all`）はリリース前に
  手元で回す（自己完結型 E2E を回しておらず、v0.11.0 から 1 件失敗していた。B-347）。nightly は Windows・macOS の単体試験と
  clippy を回す（F-346）。

- `http2` / `grpc` 系 feature が無いとコンパイルできない箇所がある。テストは十分な feature（`full`）で行う。
- **Linux の既定ビルドは `src/runtime/reactor/` を 1 行もコンパイルしない。** reactor に触れたら epoll の E2E を必ず回す（F-145）。
- **メッシュの feature（`mesh`・`mesh-istio`・`mesh-linkerd`）は `full` に入っていない。** `src/mesh/` は本体の型（HTTP/2 の
  `H2Service`・`H2StreamPlan`、Proxy-Wasm のエンジンの入口など）を使うので、それらを変えたら
  `cargo clippy --all-targets --features full,mesh-istio,mesh-linkerd -- -D warnings` も回す（F-350）。
- **Windows / macOS / BSD は Linux のテストを全て通過する不具合を持ち得る。** クロスビルド
  （`packaging/scripts/build-cross.sh --target windows|macos`）に加え、可能なら実機・VM で `cargo test` と E2E を回す
  （BSD・Linux aarch64 は `tools/qemu/`。B-69/B-73/B-81/B-88）。
- `docker/Dockerfile.*` の cacher 段と builder 段は同じ `--profile dist` でビルドする（ずらすと依存を 2 回ビルドする。F-184）。
- コンテナイメージのビルド（`docker/Dockerfile.*`）は中で `cargo test --lib` を走らせる。単体テストは
  `tests/` 配下のフィクスチャを読まない（ビルドコンテキストに無い。証明書は `rcgen` で生成）、
  io_uring を必須にしない（ビルドのサンドボックスは io_uring を拒否する。可用性を見てスキップ）。
- E2E は直接 `cargo test` せず `tests/e2e_setup.sh` を使う。残存プロセスは `pkill -x veil` で止める（`-f` は自シェルを巻き込む）。
- 詳細は [docs/guide/testing.md](../guide/testing.md)・[tests/README.md](../../tests/README.md)。

---

## ディレクトリ要約

| パス | 役割 |
|------|------|
| `src/main.rs` / `src/lib.rs` / `src/entry.rs` | エントリ / クレートルート・公開 API / 起動配線 |
| `src/runtime/` | 独自ランタイム。共有（buf/io/offload）+ `uring/`（io_uring）+ `reactor/`（epoll/kqueue/WSAPoll） |
| `src/tls_writev.rs` | rustls 暗号文の `writev(2)` 直接送出（F-150） |
| `src/veil_alloc/` | veil 専用アロケータ（F-183、`veil-alloc`）。`src/alloc_tune.rs` はアイドル時回収 |
| `src/proxy/` | HTTP/1.1・HTTP/2 の接続・要求処理・上流への転送（F-233 で機能ごとのファイルに分割。子は `use super::*`） |
| `src/config/` | 設定の型・読み込み・検証・TLS・LB・Backend（F-233 で分割） |
| `src/http3_server/` | HTTP/3 のサーバ（メインループ・バッファ経路のタスク・ストリーミング。F-233 で分割） |
| `src/wasm_plugin_config.rs` | Proxy-Wasm プラグイン設定（`wasm` feature 非依存で常にコンパイル） |
| `tests/`、`benches/` | 単体以外のテスト・E2E（`tests/e2e_tests/`）・ベンチ |
| `examples/config.toml` | 設定リファレンス（全キー網羅） |
| `docs/guide/` | 利用者向けガイド（英語、`ja/` に日本語） |
| `docs/readme/` | 日本語 README |
| `docs/history/` | 過去の AGENTS.md 全文など、経緯と教訓のアーカイブ |
| `docs/perf/` | 最新のベンチマーク結果 |
| `docs/backlog/` | 機能・バグチケット（親は `backlog.md`） |
| `docs/artifacts/` | AI 成果物・一時ファイル（git 管理外） |
| `third_party/wasmtime/` | wasmtime 36.0.24（LTS）の vendoring（B-55 / B-79 / B-155 / B-157 / B-263 / B-479 / B-528。`profiling` は外した。B-158） |
| `third_party/quiche/` | quiche 0.24.9 の vendoring（F-172、STREAM フレーム coalescing） |
| `third_party/quinn-udp/` | テスト用 HTTP/3 クライアントの quinn-udp 0.5.16 の vendoring（NetBSD/aarch64 の CMSG アラインメント。B-62/F-176/B-400） |
| `docker/` | コンテナイメージ・Windows/macOS クロスビルド用 Dockerfile・共有アセット |
| `packaging/` | 配布物のビルド（[packaging/README.md](../../packaging/README.md)） |
| `tools/perf/` | nginx 比較の性能計測ハーネス、API 経路の交互 A/B（`api_ab.py`・`veil-load/`・`api-app/`） |
| `tools/container_security/` | ファジング・カオス・h2spec/h3spec・セキュリティスキャン |
| `tools/qemu/` | BSD / Linux aarch64 の VM でのビルド・E2E（[tools/qemu/README.md](../../tools/qemu/README.md)） |
