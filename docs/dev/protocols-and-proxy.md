# プロトコル・TLS・プロキシ

[AGENTS.md](../../AGENTS.md) の憲章（設計哲学・ホットパス絶対規則・基本境界ガードレール）の下で守る、TLS と暗号・HTTP/1.1・HTTP/2・HTTP/3・静的配信・プロキシ・プロトコル準拠の現役の不変条件。
括弧内はチケット番号で、経緯は `docs/backlog/` の各チケットと [docs/history/](../history/README.md) にある。
新しい規則や教訓は、この文書の合う節へ追記する（書き方は [README.md](README.md) の「追記の運用」）。

## TLS・暗号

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
- TLS に関わる規則のうち、セッション再開のチケット鍵・キャッシュ（プロセス共有）は
  [runtime-and-platforms.md](runtime-and-platforms.md) の「アロケータ・メモリ」、乱数生成器の最初の利用
  （`tls_provider::warm_up_rng`）は同じ文書の「リスナー・ワーカー」にある。
- メッシュの信頼アンカーと失効リストは `mesh::identity::set_roots` で 1 つの値として一緒に差し替える（全部作ってから 1 回で
  入れ替える。誤りなら前の両方が残る）。失効リストの無い信頼アンカーは、失効リストを扱う前と同じ検証器・同じ関数を通す
  （空の失効リストもこれ。データプレーンの命令を増やさない。F-377）。
- 失効リストのある信頼アンカーの検証は `mesh::crl::CrlVerifier` が rustls-webpki を直接呼ぶ（連鎖と失効が先）。名前は
  `MeshServerVerifier::verify_with_crls` が最後に見る（先に見て名前の誤りで返すと、失効を見ずに済んだように見える。
  `crl_server_verifier_checks_name_last` が固定する。F-377・F-379）。
- rustls-webpki は証明書ごとに、渡した並びの最初の「効く」失効リストだけを使い（発行者の名前と範囲だけで選ぶ。配布点で分けた
  失効リストを CRL 配布点の無い証明書にも効くとみなし、authority key id を見ない）、並びは検証ごとに 1 つ。**並びには発行者の
  名前ごとに高々 1 つしか入れない**（`mesh::crl` の `Selection`）。証明書ごとに選んだものを全部並べると、ある証明書に別の証明書の
  範囲の狭い失効リストが当たる。示された連鎖には相手が何でも混ぜられるので、偽の証明書 1 枚で失効した中間が通る
  （`crl_unrelated_presented_certificates_do_not_change_the_choice`）。1 通りに決まらなければ、作れた連鎖の証明書だけで選び直し、
  それでも決まらなければ断る。**rustls・rustls-webpki を上げたら `mesh::identity::tests` の `crl_` で始まる試験が通ることと、
  `mesh::crl::rustls_error` の対応が rustls の `pki_error` と同じことを確かめる**。直接の依存 `webpki` の版の指定は rustls のものに
  揃える（2 つ目の版を入れない。F-377・F-379・B-711）。
- 失効リスト・証明書の範囲を狭める印（issuingDistributionPoint・CRL 配布点・key id）の読み手は、壊れた拡張を「無い」と
  読まずに誤りにする（広く読み違えると失効を見落とす。`x509_san::parse_crl_scope`・`parse_cert_crl_scope`。F-379）。
- **失効リストを候補から外すのは、範囲の外・違う鍵と言い切れるときだけ**。言い切れないもの（URI 以外の名前だけが合う・reasons・
  cRLIssuer・相対の名前・壊れた配布点）は選び、rustls-webpki に断らせる。黙って外すと、古い範囲の広い失効リストで失効した証明書が
  通る（`x509_san::crldp_matches`）。鍵は失効リストの authority key id を**発行者の証明書の** subject key id と比べる。検査する
  証明書の authority key id は使わない。rustls-webpki が対応を決められない IDP（URI が無い・相対の名前）は適用の時に断る。
  rustls-webpki を上げて URI 以外の名前にも対応したら、この断りを見直す（F-379）。名前どうしは
  `x509_san::names_may_match` で比べる（BoringSSL の `X509_NAME_cmp` は文字列の型・ASCII の大文字と小文字・空白を揃える。バイトの
  一致で外すと、符号化の違う新しい失効リストを見落とす）。発行者の名前の符号化が違う失効リストは、適用の時に中身の無い印
  （`List::crl` が `None`）として相手の表にも入れ、それを選んだら断る。rustls-webpki は名前をバイトで比べるので渡せない（B-776）。
- 署名を確かめる前に、相手が大きさを決められる突き合わせをしない（握手の検証はワーカーの上で直に走る）。示された証明書の CRL 配布点の
  合計が 1 KiB を超えたら、連鎖の署名を確かめてから突き合わせる（`mesh::crl::MAX_UNVERIFIED_CRLDP`。F-379・B-776）。
- メッシュの TLS のセッションの再開は信頼の世代（`mesh::identity::trust_generation`）に結ぶ。信頼アンカー・失効リストの中身を
  変える適用は `set_roots` を通す（世代を進める）。受け側の rustls の設定は `identity::server_config` で作り（`TrustBoundServerSessions`）、
  送り側は `UpstreamTls::config` で取る（`tcp`・`h1`・`h2`・`transport` を接続に直接使わない）。受け口の TLS のハンドシェイクの
  期限を延ばすときは `identity::RESUMPTION_SETTLE` より短く保つ（`const` の `assert!` がある。B-705）。受け側の表へ入れる
  判定（`TrustBoundServerSessions::writable`）は、世代を読む → 表へ入れない時間を見る → 読んだ世代と同じ世代の表にだけ入れる、
  の順を崩さない（世代を進める側は時刻を書いてから世代を進める。順を逆にすると、前の世代で検証したセッションが新しい世代の表に
  入る。`resumption_put_and_can_cache_race_with_a_bump` が固定する）。
- SDS の秘密が指すファイル（失効リスト）は SDS のスレッドの見張り（`envoy::sds::poll_crl_files`、約 5 秒）が読み直す。istio-agent は
  ファイルが変わっても秘密を送り直さない（拒否〈NACK〉した後も）。見張りは名前ごとに 2 つの枠を持つ: 受け入れた最後の秘密と、
  それより後に届いて拒否した秘密。拒否した秘密はファイルが変わったら試して通れば受け入れた枠へ移し、受け入れた秘密はファイルが
  変わったら適用し直す。拒否した秘密が受け入れた秘密の見張りを止めない（止めると、今効いている秘密のファイルに入る失効が効かない）。
  受け入れた秘密より前に届いた秘密を適用し直さない。秘密がファイルを指す項目を足すときは見張りに入れる（F-377）。
- インラインの信頼アンカーの名前（`inline:`。中身の印を持ち、出し直すたびに増える）は `identity::set_inline_roots` で入れ、
  rustls の設定を作り終えるまで返った貸し出しを持つ。設定は `identity::server_config`・`client_config` で作る（検証器がその名前の
  貸し出しを持つ）。LDS・CDS の適用の後の `identity::prune_inline_roots` が、`set_inline_roots` が入れた名前のうち貸し出しの無い
  ものを消すので、名前だけを覚えて後で引く経路を足さない（使っている名前を消す）。消す名前は入れた名前で決め、接頭辞では決めない
  （SDS の秘密の名前も `inline:` で始まり得る。F-377）。
- 検査しない設定を「黙って捨てずに拒否（NACK）する」ときは、制御プレーンが既定で送る形を拒否しないかを確かめる（istio-agent の
  `ROOTCA` は CA に失効リストが無くても空の `crl.filename` を付ける。拒否すると信頼アンカーが入らず、mTLS が全部失敗したまま
  ポッドは ready になった。B-704・B-706）。
- ユーザー空間の TLS の読み取り（`ktls_rustls`・`simple_tls`・HTTP/3 の上流の `TlsBackend`）は、close_notify を受けていて平文が
  残っていなければ、ソケットを待たずに `Ok(0)` を返す（kTLS と同じ）。印は rustls から平文を取り出す所が立てる（`Reader` が
  空でない buffer に `Ok(0)` を返すのは close_notify の後だけ。平常の経路は `WouldBlock` の腕を通るので、レコードごとの確かめが
  要らない）。見るのはソケットを待つ直前だけにする。読み取りの経路を足すときも同じ形にする（B-691）。
- 書き込み・通知・期限も同時に待つループ（HTTP/2 の接続の 2 つ）は、可読を見た後に `read` でなく `AsyncReadRent::read_ready`
  で読む。ユーザー空間の TLS の `read` は、KeyUpdate・NewSessionTicket・途中までのレコードだけだと読み取りの中で次の平文を待ち、
  ループの全部を止める。`read_ready` は `WouldBlock` を返す（受信の列を空まで読んだ後だけなので空回りしない）。中の接続を
  包む型は `read_ready` も渡す（既定は `read` なので、忘れると黙って止まる形に戻る。B-769）。
- rustls の `sendable_tls` に送信待ちが残る間は、次の返事（KeyUpdate の応答など）を列へ移さない。読まない相手が制御のレコードを
  送り続けると、返事が上限なく溜まる（認証の要らないメモリの消費）。
- 平文と close_notify が 1 回の読み取りに入ると、ソケットは可読にならない。`read` を呼ばずに可読だけを待つ所
  （`has_buffered_read_data` を見て `wait_readable_fd`）は、TCP が閉じるまで終わりに気づかない（B-770。未修正）。WebSocket のトンネル 2 つも同じで、アイドルの期限まで残る。
- クライアントの側のストリーム（`KtlsServerStream`・`SimpleTlsServerStream`）は平文・kTLS の接続でも値で移る。ユーザー空間の TLS
  だけの状態は欄にせず、`read` の周ごとの局所の値にする（B-691。`b691_server_stream_did_not_grow` が 96・72 バイトを見張る）。
- L4 の TLS 終端の中継（`src/l4/tls_relay.rs`）は、2 つの方向を接続の 1 つのタスクの中で別々に進める。守ること（B-774）:
  TLS のストリームを待ちをまたいで借りない（`RefCell` の借用は 1 回の poll の同期の区間だけ）。ユーザー空間の TLS は、可読の待ちを
  張っていない間だけ読む。待ちを省くのは `take_pending_plaintext`（復号済みの平文と close_notify）が真のときと、直前の読みが
  16,384 バイト以上で、フィルタが空を返さなかったときだけで、`WouldBlock` なら待ちへ戻る。平文・kTLS の受信
  （io_uring の RECV）は完了まで持ち続ける。起きた方向だけを poll する。片側の終わりは相手への半クローズにし、残った方向を続ける。
  上流への書き込みの誤りはその方向だけを終え、上流が途中で切れたら close_notify を送らない。
- カーネルはソケットの失敗（リセット・再送の時間切れなど）を 1 度しか返さない。書き込みが EPIPE 以外の誤りを受け取ると、同じソケットの
  読み取りは残りのデータの後に EOF（`Ok(0)`）になる。読み取りの誤りだけで切り詰めを見分ける作りは、もう片方の方向の書き込みがリセットを
  受け取ると見落とす（Linux で確かめた。B-774）。
- `tls_writev::ClientTlsWrite` は上流の HTTP/2（`MuxIo`）と L4 の中継のクライアントの側の両方が使う。
- 「両端が相手を読まずに N MB ずつ書き切る」試験は、正しい中継でもソケットのバッファが足りなければ止まる。片方向の書き込みが
  止まるまで送り、その間にもう片方向が流れることを見る（B-774・B-836）。
- 上流の応答を `UpIo` のような包みで読むときは `eof_was_clean` を中へ渡す。長さの無い本文の終わりは `Ok(0)` かつ `eof_was_clean` が
  真のときだけ（読み取りの誤りは終わりにしない。F-282・B-775）。

## HTTP/1.1・HTTP/2・HTTP/3・静的配信・プロキシ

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
- 上流の HTTP/2 の応答は、`RespRx` を通して読む。`Reset` を見ないままの `None` だけが正常な終わり
  （アクターは、END_STREAM まで受けて全部渡した後か、`Reset` を渡し終えた後にだけ、送信端を `finish` で閉じる）。チャネルが閉じたことだけで完了とみなさない（`Reset` を `try_send` で積む形は、満杯のとき知らせごと
  消え、切れた応答が 200 の完了としてキャッシュにまで入った。B-771）。終わりを知らせる新しいチャネルも、印の無い閉じ方が誤りに
  なる向きに作る。
- 上流の HTTP/2 の受信ウィンドウは、応答のチャネルが満杯で保留を残したストリームだけが数える（`upstream_mux` の `ST_TRACKED`）。
  保留の無いストリームは、WINDOW_UPDATE していない分がウィンドウに届き得ない（窓の半分 + 読み取り 1 回 + 1 フレーム。定数の関係は
  コンパイル時に確かめる）ので、DATA の経路は `state` の 1 バイトが 0 かを 1 回見るだけ。ストリームの新しい状態は `bool` を足さずに
  `state` の印にする。印は受け手が追いついていても立つ（1 回の読みに 1 本宛ての断片が 8 個を超えたとき）。まとめる（写す）のは、列に
  断片が 64 個溜まってからだけ。応答の列へ積む所を増やすときは、上流が繰り返せる口（ウィンドウに数えない HEADERS・WINDOW_UPDATE など）でないか、
  断るのが 1 回だけかを確かめる（B-790・B-791）。
- DATA の詰め物（長さの 1 バイトを含む）は、受信ウィンドウに数え、受けた時点で返す（返さないと、詰め物を付ける相手が止まる。B-790）。
- 上流の HTTP/2 で書き込みが失敗した・止まったら、送るのだけをやめ、届いている応答を読んで渡す（`upstream_mux` の `read_out`）。
  書けない接続の扱いは平常の輪に旗を足さず、この別の輪に書く。やり直せる誤り（`retryable: true`）にするのは、失敗した書き込みより後に
  開かれたストリームだけ（失敗した書き込みに入っていた HEADERS は、一部が届いたかを区別できない）。上流への書き込みは
  `WriteWatch::write_all` を通す（`io.write_all` を直接呼ぶと期限が無い）。タイマーは接続に 1 つを使い回し、書き込みごとに張らない（B-793）。
- 上流の HTTP/2 の送信キュー（`Inner::out`）にアクターの外から積むのは `H2Mux::open` の HEADERS・CONTINUATION だけにする。既に開いている
  ストリームの HEADERS（トレーラ）を外から積むと、書き込みの失敗のときに、送り済みの要求を「やり直せる」と誤る（`first_unsent`。B-793）。
- 上流の HTTP/2 の接続に新しい要求を割り当てるかは `H2Mux::has_capacity` だけで決める。未送信の列の上限（`MAX_UNSENT`）もここで見る。
  当たった接続はプールが飛ばして次か新しい接続を使うので、上限を足すときも新しい誤りを作らず、同時数の上限と同じ道を通す（B-832）。
- 少しずつ進む書き込みの試験は、許した分だけ進む接続（`B832Io`）で作り、書いたものをソケットへ出さない（B-832）。
- 上流の HTTP/2 のアクターは、書き込みを待つ間も読む（`upstream_mux` の `WriteWatch`）。io_uring の書き込みの「2 度目の Pending」は
  止まりの印にならない（SEND は park まで提出されず、その前の通知でアクターが起きる）。待つ間に見るものは `Alarm` のビットで知らせ、
  待たされた書き込みにタイマー・SQE・システムコールを足さない（B-833）。
- ソケットを読むのは `WriteWatch::poll_readable` が真を返した直後の 1 回だけにする。可読の待ちを張ったまま読むと、古い可読が残り、
  io_uring の RECV が次のデータまで待って、通知も期限も見なくなる（B-833）。
- 書けない間は、要求の本文を積まず、読んで生まれる返事は `MAX_UNANSWERED` までにする（B-833）。
- 書き込みを待つ間に読むのは、接続を閉じると決まる前に始めた書き込みだけ。閉じると決まってから始めた書き込み（GOAWAY を運ぶ）は、
  読まずに、完了か見張りの期限を待つ。読んで捨てると、GOAWAY 無しで接続が切れる（reactor では、協調の予算切れで 1 回目の poll が
  待つので約 1/16 で起きた。B-856）。
- 待つ間に閉じると決まったら、読んだ枝でも、読まずに駆動した枝でも、その場で書き込みを諦める（後ろに積まれた GOAWAY は書けない。
  B-856）。
- 書き込みが止まっている間の接続の終わり方は、EOF でも誤りでも、`first_unsent` 以降をやり直せる誤りにする（B-833）。
- 書き込みの後の失敗を見る試験は、アクターが応答を先に読み終えると、直さなくても通る。書き込みを失敗させる接続（`B793Io`）を使うか、
  上流に送らせる前に実行器ごと止める（B-793 の TCP の RST の試験は、1 度これで素通りした）。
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
  試験の補助の AF_UNIX の socketpair も同じ（NetBSD の AF_UNIX は約 230KiB まで。B-636）。
- quiche は `third_party/quiche` の vendoring 版を path 依存の `veil-proxy-quiche` で使う（F-238）。主な差分は「複数ストリームの
  STREAM フレームを 1 パケットへ詰める」1 行（upstream は fuzzing 時のみ。外すと小応答が 1 リクエスト 1 パケットに戻る。
  F-172）。ストリームの送る順は quiche の lib の試験（パケットの中の STREAM フレームの順）が確かめる。
  `crate-type` は `["lib"]` だけにする（cdylib を戻すと cargo-zigbuild の macOS クロスビルドがリンクで失敗する。F-184）。
- 静的配信のパス解決に `canonicalize()` を使わない（dirfd 相対 `openat2`/`O_RESOLVE_BENEATH`。`openat2` は seccomp 許可必須。F-153）。
  同じディレクトリの fd の下を 1 段ずつたどって再判定するのは、カーネルが絶対シンボリックリンクなどを断ったとき（Linux=`EXDEV`・
  `ELOOP`、FreeBSD=`ENOTCAPABLE`。B-89・B-621）と、Linux の `openat2` の `EAGAIN` がやり直しの後も続いたとき（B-753）だけ。
- `RESOLVE_CACHED` の無い `openat2(RESOLVE_BENEATH)` の `EAGAIN` は失敗ではない（`..` の確かめが、システムのどこかの rename・mount と
  重なった。世代はシステムに 1 つなので関係の無いディレクトリでも起きる）。待たずに決まった回数だけやり直し（`retry_races`）、
  続けば上の再判定へ回す。`RESOLVE_CACHED` 付き（ワーカーの上）の `EAGAIN` は offload へ回し、ワーカーの上ではやり直さない。
  `openat2` を呼ぶ所を足すときも同じにする（B-753）。
- 静的配信の要求は、自分のルートが開いたディレクトリのハンドル（`cache::StaticRoot`）の下だけを開く。ルートをパスで選ばない
  （深い順の前方一致・ルートの表の検索をしない）。要求の名前（`rel`）を絶対パスへ組み直して名前で開き直さない（索引・事前圧縮の
  兄弟も同じハンドルの下の `rel`）。開く関数そのものが `..`・`.`・空・絶対の段を断る（`check_rel`。どの OS でも）。開けていない
  ルートは 404 で、ほかのルートのハンドルを借りない（B-621）。
- 静的配信のキャッシュのエントリ（open_file_cache・静的コンテンツ・圧縮結果・事前圧縮の兄弟の有無）は、開いたハンドルの id を
  キーに持ち、ほかのハンドルを通る要求には見せない（B-621）。
- ハンドルは不変（fd を 1 つだけ持ち、中身を差し替えない。`dup3` で同じ fd の指す先を変えない。要求が 2 つのディレクトリを見ない）。
  付け替え（リロード・監視）は新しいハンドルを開いてルートのスロット（`cache::RootSlot`）へ置き、版を上げ、古い id のエントリを
  掃く。処理中の要求は持っているハンドルで最後まで応え、古いディレクトリは参照が無くなった時点で閉じる（B-621）。
- 封じ込めは時間に依らない（猶予・期限で外すルートの表を作らない。B-621）。
- ワーカーのルートの表は、ハンドルとそれを取った時のスロットの版を持つ。表の値から借りる要求の増分は版の読み取り 1 回（Acquire）
  だけで、ロック・確保・原子的な書き込みを足さない。版が違えば冷たい経路でそのルートを表から外す。表に無い値（トラフィック制御が
  要求ごとに作る `Backend`）は、版の読み取り 1 回とワーカーごとの写し（スレッドローカルの `Rc`）の照合で借り、全ワーカー共有の
  参照カウントを要求ごとに増減しない（`arc_swap` の Guard は `.await` をまたいで持てない。B-501）。捨てたハンドルの id のエントリの
  掃除は監視とリロードのスレッドだけが行う（ワーカーの Drop は id を積むだけ。B-621）。
- 1 つのファイルのルートは、ファイルのあるディレクトリのハンドルと設定に書いた名前を持つ。名前（`path` の最後の段）は要求が
  ハンドルの下で開くときにだけ解決する。設定の読み込み・監視・遅れて開く・登録簿のどこでも、名前を正規化・解決しない
  （解決するとディレクトリに書ける者がリンクで先を外へ向けられる。読み込みの検査が外へ出るリンクを断るのは、確かめるだけで
  解決した先を使わない。B-621 の 2 回目）。
- 静的配信のキャッシュ（4 つ全部）へ入れた後に、ハンドルがまだ新しい要求に使うものか（`StaticRoot::is_current`）を確かめ直し、
  退いていたら入れたものを除く（入れる前の確かめと入れるまでの間に、付け替え・リロードが退かせて掃除を済ませていると、そのエントリは
  誰も掃除しない。ミスの経路だけ。B-621 の 2 回目）。
- 静的配信の 4 つのキャッシュは、プロセスに 1 つの共有の表（ミスの経路・掃除・統計だけが触る）と、ワーカーの索引
  （`cache::local`。`thread_local` の `RefCell`）の 2 段。当たりの経路は索引だけを引き、共有の表の錠・エントリの参照カウント・
  共有の原子的な書き込みに触れない（読むのはエントリの `dead` 1 回とルートの監視の世代だけ。要求ごとの複製はワーカーの `Rc` と、
  ワーカーが `Bytes::from_owner` で作った本体）。共有の表のエントリは入れた後は変えない（変えるなら新しいエントリで置き換える。F-361）。
- 同じ内容の入れ直しは置き換えにしない。置き換えは `dead` と死んだ数を動かし、全ワーカーに見回りをさせる。要求ごとに通る入れ直し
  （open_file_cache の当たらない静的配信の本体）は、錠を取る前に共有の表を読みで引き、同じ版なら何も作らずに戻る（期限を延ばす
  なら、延ばす分だけを原子変数に書く。書くのは期限の切れた後だけで、当たりは読むだけ）。置き換えるときの数の足し引きは、表に
  ある値の長さで行う（新しく読んだ長さで置き換えて数を直さないと、以後の除く側がずれる。F-361 の見直し 1・2）。
- ワーカーの索引の上限は、そのキャッシュの共有の表が持ち得る最大の数（プロセス全体の値。ルートの上限がグローバルより大きく
  なり得るものは、設定の読み込みで全ルートの大きい方を求める）。引いた要求のルートの上限で索引を外さない（索引はルートに共通。
  上限の小さいルートの 1 回の要求がほかのルートの参照を外す）。要求のルートの上限が 0 なら索引に入れない（F-361 の見直し 4）。
  入れるときに外すのは `EVICT_STEP` 件まで。リロードで上限が下がった後の残りは、見回りの点とアイドル点が予算の中で削る
  （1 つの要求に、前の上限に比例する仕事を負わせない。F-361 の 3 回目のレビュー c2-2）。
- 索引から外した参照の最後の解放（fd の close・本体の free/munmap・FreeBSD の共有メモリ）をワーカーで走らせない。
  `Local::retire` で最後の参照の中身を `Grave` へ移し、見回りの終わり・アイドル点・`GRAVE_FLUSH` 件でまとめて 1 つの閉包で
  FS のプールへ渡す（`offload_detached`。中身ごと・見回りの 1 歩ごとに投げない。渡す 1 回は共有の数の加算・`Mutex`・
  `futex_wake` を払う）。渡すより落とす方が安い小さい中身（兄弟の表のエントリ）はその場で落とす。`Held` を足すときは `retire` で
  中身を `Grave` へ移す。索引の参照が、ほかのエントリの参照を覚えるとき（兄弟の表の参照が兄弟の open_file_cache のエントリを
  覚える）は、要求がまだその参照を持っていて `Rc::try_unwrap` が失敗しても、覚えたものを取り出して手放し、外れた参照には以後
  覚えさせない（要求の間 fd を持ち続け、要求の終わりにワーカーで閉じる。F-361 の見直し 5・3 回目のレビュー c2-1・c2-4）。
- 共有の表からエントリを除く経路（置き換え・上限・無効化・掃除・空にする）は、全部が表の錠の中で `dead` を立て、錠を出てから
  `local::note_death()` を呼ぶ。立てずに除くと、ワーカーは手放さずにその版を返し続ける（F-361）。
- 共有の表の数（件数・大きさ）は、入れる側が表の錠の中で `fetch_add` して前の値を上限と比べ（超えたら戻して断る）、除く側も錠の
  中で引く。錠の外で読んで比べる・錠の外で増減すると、並行する挿入で上限を超え、並行する無効化で数がずれる（B-690）。
- 索引の `RefCell` の借用は、`.await`・キャッシュのほかの関数・エントリの破棄（fd を閉じる・最後の参照を落とす）をまたがない
  （除いたものは借用を終えてから落とす。F-361）。見回り（死んだ数が動いたときだけ。引く要求ごとに `SCAN_STEP`、アイドル点ごとに
  `IDLE_STEP` 件まで）の 1 回の仕事に上限を付ける（アイドル点はほかの接続の要求の処理の途中でも来る。F-361）。
- 索引を作るのは `cache::local::enter_worker()` を呼んだスレッド（`spawn_worker_thread` のワーカー）だけ。データプレーンの
  スレッドを足すときは呼ぶ（呼ばないと要求ごとに共有の `Arc` を増減する）。offload・監視・リロードのスレッドでは呼ばない
  （手放すアイドル点が無く、外れたエントリの fd を持ち続ける。F-361）。
- open_file_cache の fd はエントリに 1 つで、全部の使い手がオフセットを明示した同期の読み取り（`pread`・`sendfile`）だけで使う。
  io_uring に渡さない。別のスレッドへ渡すときは `LocalFd::shared()` の `Arc` を渡す（ワーカーの `Rc` を渡さない。F-361）。
- ファイルの同一性（`FileId`）は装置・inode・変更時刻（unix は ctime の秒とナノ秒。Windows は作成時刻）。版の比べ
  （`FileVersion`・`FileIdent`）から落とさない（ext4 は消したファイルの inode の番号をすぐ使い回す。B-624）。
- kqueue の監視は、中身をルートのハンドルの fd の複製から付ける（監視するディレクトリと配信するディレクトリを分けない）。付け直しは、
  新しい監視を付けてから前の監視を外す（付けられなければ前のまま）。capability mode に入った後は絶対パスを開かない。FreeBSD の
  静的配信のディレクトリの fd の権利には `CAP_EVENT` を含める（B-621 の 2 回目）。
- FreeBSD の静的配信はヘッダも `sendfile(2)` の `sf_hdtr` で 1 syscall（平文 HTTP/1.1 のみ。TLS 経路に通すと平文漏洩。F-155）。
- HTTP/2・HTTP/3 の静的配信は `static_file_cache` と `open_file_cache` をセットで有効にして初めて offload ゼロになる（F-157）。
- Linux の静的配信の open・`statx`・読み取りは、カーネルのキャッシュで済むときだけワーカーの上で行う（`openat2` の
  `RESOLVE_CACHED`・`preadv2(RWF_NOWAIT)`。`EAGAIN`・非対応はその場で offload へ回す。ブロックし得る形で呼ばない。F-304）。
- FreeBSD の平文 h2c は、静的コンテンツキャッシュの本体（共有メモリ。`cache::shm`）の DATA を `sendfile(2)` + `sf_hdtr`
  で送る（`Http2Connection::enable_zero_copy` は平文の h2c のリスナーだけで呼ぶ。TLS で呼ぶと平文漏洩。F-240）。
- プロキシのキャッシュのストアの使用量は、入れる前に上限の中で予約し（比べて交換。足してから戻さない）、消したエントリの分だけ
  引く（全部を消すときも 0 を書かない）。置き換えは新しいエントリの全部を先に予約し、断ったら古いエントリに触らない（F-355）。
- プロキシのキャッシュのディスクの層（`cache::disk`）は、ファイルを作る・書く・名前を変える・消すのを層のスレッドだけで行い、
  大きさとファイルの数を作る前に予約し、消し終えてから返す（消せないものは数えたまま）。書けたか分からない分は多い方に数える。
  受け取る先へ渡すのは名前を変えた後だけで、開くたびに（装置, inode, 大きさ）を比べる（F-355）。
- ディスクの層が消すのは、自分が作る形の名前だけ（`live-<16 桁>` / 2 桁 / `<16 桁>`・`.w-<16 桁>`。種類と `st_dev` も見る）。知らない
  名前が 1 つでもあれば、準備は何も消さず・作らずに断り、動いている間に見つけたら使わない。層の置き方を変えるときは、作る側と
  この形の検査（`sys::is_gen`・`is_shard`・`is_body`）を一緒に変える。変えると前の版の世代を「知らない名前」と読むので、
  前の版の形も受け付けること（F-355）。
- ディスクの層が信用するのは `disk_path` のディレクトリの fd だけ（持ち主と `mode & 0o077`）。親の持ち主・許可は見ない
  （k8s のボリュームの下に置けなくなる）。以後の操作は全部その fd から相対にし、パスを解決し直さない（F-355）。
- 特権のあるうちに、ほかの利用者が書けるかもしれない場所へ作って渡す（`mkdir` → 開く → `fchown`）ときは、親を 1 回だけ開き、
  作るのも開くのもその fd の下で行う。`O_NOFOLLOW` は最後の段にしか効かないので、パスで 2 回解決すると、途中のディレクトリを
  差し替えられて別のものを渡す（F-355）。
- ディスクの本文を送り終えるまで `Arc<DiskBody>` を持つ。開いた fd だけを残して先に落とすと、予約が返った後もディスクの場所が
  空かず、`max_disk_size` より多く使い得る（F-355）。
- 前の世代の残り（消せない・読めない）がある間は層を使わない。残り物を数えて使い始める形にしない（読めないものは数えられない。F-355）。
- HTTP/1.1 のパイプラインで次の要求のヘッダが届いている間は、応答を `write_or_hold` でストリームに溜め、次の要求の無い要求の
  応答と一緒に 1 回で送る（F-322）。ソケットへ直接書く経路（`sendfile`・`splice`・トンネル等）を足すときは、その前に `flush_held` を
  呼ぶ（ストリームの読み書きは溜めた分を先に送るが、fd を直接使う経路は送らない）。
- HTTP/2 の要求は、HEADERS の直後に END_STREAM 付き DATA の全量が読み取りバッファに見えていれば溜める経路で起動する（本文の
  チャネル・中継のタスクが消える。見るだけで読み進めない。分割して届いたら従来のストリーミング。F-298）。トレーラは `write_buf` に積む
  （別に `write_all` すると応答ごとに `send(2)` が 2 本になる。B-333）。
- HTTP/2 のストリームはプールのスロットの中で作ってその場で 1 回 poll する（`spawn_inline_with`。両バックエンド。全部 spawn してから実行すると
  future の状態がキャッシュから落ちて、命令数は同じでサイクルが倍になる。F-158/F-300）。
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
  POST 等は再送しない。再送用の複製は要求バッファのプールから取る（`clone()` しない）。「切れていた」は、要求（見出し・本文）を
  書けなかった、または応答の最初のバイトの前に EOF・読み取りの誤りになったときだけ（`Relay::Dead`）。見出しの期限切れ・上流が
  答え始めた後の失敗（1xx の後を含む）・食い違うフレーミング・大きすぎる見出し・veil 自身のディスクの書き込みの失敗は再送しない
  （遅いだけの上流へ同じ要求を 2 回送る。B-629）。最初のバイトの前かは受け付けた要求に命令を足さずに見る（ユーザー空間の中継は
  蓄積の `Vec` の容量が 0 のままか、splice の経路は 0 で埋めた見出しのバッファの先頭）。応答の見出しの期限は流す経路も溜める経路も
  `BACKEND_HEADER_TIMEOUT`（10 秒）で 504。
- 上流のプール接続はアイドル 1ms 以上のものだけ `MSG_PEEK` で生存確認して取り出す（B-93）。閾値を外して毎回確認すると
  プロキシ要求ごとに syscall が 1 本増える。平文は未読データも破棄する。TLS（ユーザー空間の rustls）は、`MSG_PEEK` が未読の
  データを見つけたときだけ、届いたレコードをブロックせずに読み切って rustls へ渡して調べ（`pool::tls_unread_only_handshake`。
  読むのは最大 32 KiB、それでも届いていれば捨てる）、握手のレコード（NewSessionTicket・KeyUpdate）だけが、レコードの境目
  まで届いていれば使い続ける。close_notify・EOF・誤り・平文（上流が書いた 408 等）・rustls が送りたいレコード（TLS 1.2 の
  再交渉の求めに返す no_renegotiation の警告等。KeyUpdate の返事は rustls が `tls_bytes_to_write` の外で次の書き込みまで
  持つので、ここには出ない）が出たら捨てる。読んだものがレコードの途中で終わった（見出しの 5 バイトを追って見る）ときも
  捨てる: TLS 1.3 の暗号化したレコードは外側の種別が全部 application_data なので、途中までのレコードは大きな応答の最初の
  断片かもしれない。kTLS で受信している接続（rustls のセッションが無い）の未読のデータは捨てる（制御のレコードは
  `MSG_PEEK` が `EIO` で返すので、見えるのは上流が書いた平文。途中までのレコードはカーネルが復号できず `MSG_PEEK` が
  `EAGAIN` を返すので、使い続ける。見分けられない）。アイドルの接続の確認は `MSG_PEEK` 1 回のまま増やさない（判定は
  閉包で渡し、未読のデータのときだけ呼ぶ）。取り出すとき（`HTTPS_POOL` の `get`・`h3_pool_get`）と返す前の確かめ
  （`h3_pool_put_unused`）で同じ判定にする。TLS の接続を未読のデータで一律に使い続けると、上流が close_notify を送って
  閉じた接続で本文のある要求が 502 になり、上流が書いた 408 を次の要求の応答として返した（B-661）。
- 応答を読む間に close_notify を受けた TLS の上流の接続（上流が最後のレコードのすぐ後ろに送り、TCP は開けたまま）は
  プールへ返さない。印は読み取りが立てる F-282 の `eof_was_clean`。ソケットに未読のバイトが残らないので、取り出すときの
  `MSG_PEEK`・`poll` では見分けられない（B-661）。プールごとに:
  - `HTTPS_POOL`: `HttpsConnectionPool::put` の最初で、ストリームの `eof_was_clean` を見る。
  - HTTP/3 の上流のプール: 応答の後に返す前の `BackendIo::is_clean` が、TLS の close_notify の印と復号済みの平文の残り（B-104）を
    見る。
  - メッシュの HTTP/1.1 のプール: `mesh::upstream::h1_put` の最初で、`UpIo` の `eof_was_clean`（中の接続へ渡す。B-775）を
    見る。平文の接続は常に真を返すので除く。
  - 多重化の接続（`H2_MUX_POOL`・メッシュの `H2_POOL`・`HBONE_POOL`）: 返す処理が無い。接続ごとのアクタが読み続け、GOAWAY で
    新しいストリームを割り当てなくなり（`has_capacity`）、TCP の EOF・読み取りの誤りで閉じた印（`is_dead`）が立つ。
  - 新しいプールを足すときも、返す処理を持つなら同じ確かめを入れる。
- HTTP/1.1 で応答の後に閉じるときは、上流の応答ヘッダを流す経路でも `Connection: close` にする（`compress::set_h1_close`。
  閉じるかどうかを応答ヘッダを作る箇所まで渡す。付けないとクライアントは閉じられる接続で次の要求を送る。B-360）。
- HTTP/1.1 で要求の本文を全部読まずに答える出口は、`Connection: close` で返し、ストリームに読み捨ての印を付ける
  （`defer_body_drain`）。読み捨ては、`handle_requests` が閉じる 1 か所でアクセスログ・メトリクスに記録した後に `CloseDrain` を
  返し、呼び出し側（`detect.rs`）が行う（未読のまま閉じると RST で応答が消える。出口でその場で `lingering_drain_before_close` を
  待つと、記録の所要時間に最大 2 秒が入る。B-102・B-599・B-600・B-613・B-632）。`CloseDrain::run` は先に送信側を閉じてから
  （溜めた応答を送り、切れた応答でなければ close_notify、`shutdown(SHUT_WR)`。nginx の lingering close と同じ）読み捨てる。
  閉じずに読むと、接続の終わりで区切る応答・切れた応答の終わりが読み捨ての上限（無通信 200ms・全体 2 秒）まで届かない。
  veil から閉じる（クライアントは閉じると言っていない: 502・504・408・区切りの無い応答・切れた応答）ときは、印や `pipelined` が
  無くても `CloseDrain` を通す（上流を待つ間にクライアントが書いた、まだ読んでいない次の要求が受信の列に残り、RST で応答が
  消える。B-626 の見直し 3）。close_notify を送るかは `Drop` と同じ判断（`truncated` なら送らない）で、送った後の `Drop` は
  もう送らない。接続の集約（F-303）で閉じる接続も veil から閉じる: `client_wants_close` に畳んで下へ渡す（応答に
  `Connection: close`）うえで、割り当てを取れたときだけ読み捨ての印を付ける（`take_shed_close`。印が無いと、閉じると言った
  要求として読み捨てずに閉じ、まだ読んでいない次の要求で RST になる。B-626 の見直し 4）。
  Proxy-Wasm のモジュールの閉じる求め（`LocalResponse::close`。B-736）で閉じるのも veil から閉じる: `client_wants_close` に畳まず
  別の値で持ち、書き手の `close` と「閉じるか」の判断にだけ使う。読み捨てを外してよいかは、いつもクライアントが閉じると言ったか
  （畳む前の `client_wants_close`）だけで決める（畳むと読み捨てずに閉じ、まだ読んでいない次の要求で RST になる）。
- HTTP/1.1 の閉じる前の読み捨て（`lingering_drain_before_close`）と HTTP/2 の GOAWAY の後の読み捨て（`close_with_goaway`。
  B-687）は、close_notify を送った後の rustls へ受信を渡さない（ユーザー空間の TLS の接続は、復号せずに生のソケットを読み
  捨てる。述語はどちらも `decrypts_in_user_space` で、型の分からない HTTP/2 は `AsyncReadRent::socket_under_user_space_tls`
  で受け取る。ストリームを包む型を足すときは中へ渡す。既定の `None` のままだと rustls で読む。kTLS の受信と平文はストリームの
  `read`）。rustls は close_notify を送ると
  致命的なアラートを送った印を立て、その後に壊れたレコード・復号できないレコードを受けると `debug_assert!` で panic する
  （debug ビルド。release でも捨てるデータの復号が無駄。B-626 の見直し 4）。どのモードの読み取りも実行器を通る（io_uring は
  読み取りごとに完了を待ち、reactor は `COOP_BUDGET`・`EVENT_INTERVAL` で譲る。FreeBSD の AIO は投げた読み取りは完了を待ち、
  `EAGAIN` のフォールバックの直接の `read(2)` は `COOP_BUDGET` で譲る。B-626 の見直し 5）ので、読み捨てに譲るための `sleep` は置かない
  （以前のユーザー空間の TLS の `read` は受信の列にデータがある間は待たずに返したので、`runtime::park_round` で park を通ら
  なかった周回だけ期限 0 の `sleep` を足していた。B-601。生のソケットを読むようにして外した）。
- HTTP/1.1 の中継の関数は、クライアントへ書いたかを `Relay` で返す（`Answered`: 書いた・書き始めた。書き込みの失敗を含み、
  呼び出し側はもう何も書かない。`Unanswered`: まだ何も書いていない。呼び出し側が 502・504 を返す。`Dead`: 上流の接続が応答の前に
  切れていた。F-177 の再送の唯一の候補で、再送しなければ 502。`Client`: 要求の本文がクライアントの側で終わった）。送ったバイト数と
  ステータスから推し量らない（B-602・B-629）。
- 要求の本文の中継は、どちらの側で終わったかを返す（`BodyEnd`・`ChunkedTransferResult::Ended`）。クライアントの側の終わり（チャンクの
  形の誤り 400・止まった本文 408〈本文の期限 `client_body_timeout_secs`〉・上限を超えた chunked の
  本文 413・閉じたクライアントには書かない）は上流の失敗でない: `Relay::Client` で返し、`forward::answer_client_body_end` が答えて
  読み捨ての印を付け（`CloseDrain`）、上流の接続はプールへ戻さず、stale-if-error も返さず、サーキットブレーカー・外れ値の排除に
  数えない。上流へ書けなかったときだけ 502（B-627）。
  数えない印はステータスに足す `CLIENT_ENDED`（`handle_proxy` が成功でない枝〈`record_unsuccessful`。`#[cold]`〉でだけ見て外す。
  受け付けた要求の比較は `status < 500` の 1 つのまま）。h2c の本文の読み取りの失敗・gRPC の大きすぎる本文も同じ。
- **要求の本文の期限は、中継のクライアントの側の「届かなくなってから」の期限（idle timeout）。上流への書き込みの待ちを決して
  その期限で包まない。** ルートの `client_body_timeout_secs`（`transfer::body_idle_timeout`。0 はルートの値なしで `READ_TIMEOUT`、
  大きすぎる値は溢れない上限に抑える）を、クライアントの読み取り・読めるまでの待ちごとに掛ける（届けば次の待ちで数え直す）。
  HTTP/1.1 の全部の本文の読み手（`transfer_exact_bytes`・`transfer_chunked_body`・splice の `splice_body_transfer`・
  `read_full_request_body`〈h2c の上流・Proxy-Wasm の要求本文の段・ハンドラ〉・`pump_api_body`・`pump_api_chunked_body`・
  本文を使わないルート〈Respond・File・Memory・Redirect〉が応える前の `drain_request_body`〈止まれば 408〉）が同じ。応えた後の
  読み捨て（Proxy-Wasm のローカル応答の後の `drain_request_body`・`CloseDrain`）は応答を済ませているので、固定の期限のまま。
  中継の全体を本文の期限の `timeout` で包むと、届き続けている長いアップロードを 408 で切り、上流が読まなくなった本文（上流の
  失敗。`WRITE_TIMEOUT` の後に `BodyEnd::Upstream` → 502・記録）をクライアントの 408 にして記録しない（B-707。v0.11.0 までの
  ユーザー空間の `Content-Length` の中継がそうだった）。HTTP/2・HTTP/3・利用者の文書（`routing.md`）・nginx の
  `client_body_timeout` も同じ意味。費用は以前の `timeout(READ_TIMEOUT, read)` と同じ（待ちごとにタイマー 1 つ。見出しと一緒に
  揃った本文にはタイマーを作らない）。本文の全体の期限・最低の速さ（少しずつ送り続けて接続を持ち続けるクライアントへの備え）は
  別の機能（F-378）。
- **要求の本文の大きさの上限はルートの `max_request_body_size`（chunked は `max_chunked_body_size`）で、どのプロトコルでも同じ
  （10 MiB より上げられる）。** veil 全体の値は経路を見る前の安い断りと、ルートが決まる前に溜める量の上限にだけ使い、その値は
  全ルートの上限の最大（`l7::max_buffered_request_body`。最低 10 MiB。設定の読み込み・リロードで決め直す）にする。固定の
  `MAX_BODY_SIZE` を天井にしない（B-709: HTTP/1.1 は経路を見る前に 10 MiB で断り、ルートの上限を上げても受け取れなかった）。
  経路を見る前の断りは、まず定数と比べ、超えたときだけ共有の値を読む（10 MiB 以下の要求の費用を変えない）。本文を溜めてから
  送る経路（Proxy-Wasm の要求本文の段・h2c の上流・HTTP/2・HTTP/3 の溜める経路・ハンドラ）は、溜める量に必ず上限（ルートの
  上限・全ルートの最大・`[api] max_body_size`）を持たせる。
- 応答を書き始めた後にクライアントへ書けなかった（去った・読まない）要求は、上流のステータスで記録して閉じる（中継の関数は
  `Relay::Answered(status, .., true)`、HTTP/2 の上流への中継〈`proxy_h2c`・`proxy_h1_via_https_h2`〉は `Some((stream, status, ..,
  true))`）。`None` を返して上流の失敗に数えない（クライアントが健全な上流のサーキットブレーカーを開かせる。B-699）。中継が返す `None` は
  502・504 を書けなかったときだけ。
- サーキットブレーカーの HalfOpen のプローブ（B-651）: サーバを選ぶ前の候補の絞り込み（`UpstreamGroup::candidates`）はプローブを
  使わずに見る（`CircuitBreaker::would_allow`）。使うのは、選んだサーバへ送ると決めて結果を記録する経路だけ
  （`UpstreamServer::admit`。HTTP/1.1 の `handle_proxy`、HTTP/2 の溜める経路・流す経路、HTTP/3 の溜める経路・流す経路の
  `classify`）。結果を記録しない経路（WebSocket・キャッシュの裏の取り直し・Proxy-Wasm の呼び出し・gRPC の実行器）は `admit` を
  呼ばない。`admit` した要求は、結果を記録する（`record_request`）か、記録しないで終われば `UpstreamGroup::record_unfinished` で
  プローブを返す（クライアントが去った・要求の本文がクライアントの側で終わった・HTTP/3 の上流へ送る前に断った。新しい「切れた」
  経路を足したら、ここも呼ぶ）。返せないで終わる要求（フューチャが落とされた）は HalfOpen の時計（使い切ってから
  `open_duration_secs` の間に結論が出なければ、HalfOpen のまま新しいプローブを配る。成功の数は残す）が拾う。時計で Open へ
  戻さない: 応答が `open_duration_secs` より長いプローブ（SSE・ロングポーリング・大きなダウンロード）はまだ走っているだけで、
  Open へ戻すと後から届いた成功が捨てられ、ブレーカーが閉じなくなる（W17a の見直し）。Closed の速い道（`allow_request`・`record_success`・
  `record_failure` の Closed の枝）には何も足さない: `admit` は状態のコード（遷移のたびに錠の中で書くアトミック）を 1 回読むだけで
  錠を取らず、HalfOpen の判定・プローブの返しは `#[cold]` の関数に置く。1 回分のプローブで閉じられない値（`half_open_probes = 0`、
  `success_threshold > half_open_probes`）は設定の検査（`validate_config`。起動・リロード・`veil -t`）で断る。黙って直さない（B-698）。
- 要求の本文の終わりより後ろまで読めたバイトは次の要求のもの。呼び出し側へ返し（`pipelined`）、捨てない（捨てて接続を続けると、
  次の要求の残りを要求として解析する＝要求の密輸。返せない経路は応答の後に閉じる。B-626）。上流へも送らない（F-236）。h2c の上流も
  返す。ループへ戻すのは `hand_back_pipelined` だけで、CR・LF 以外を戻した接続はパイプラインとして数える（集約〈F-303〉で
  閉じない。B-500。本文の後ろの余分な CRLF だけでは数えない。B-626 の見直し 3）。本文の無い要求の後ろを見る `is_pipelining` も
  同じ判定（`carries_a_request`）を使う。ただし最初のバイトで決まる場合（空・CR と LF 以外）は呼ばず、最初のバイトが CR か LF の
  ときだけ呼ぶ（B-626 の見直し 4。`!rest.is_empty() && carries_a_request(rest)` は、呼ばれない後ろが空の要求でも io_uring の
  dist で要求あたり +7 命令だった。下の「レジスタの割り当て」）。
  戻した次の要求を読まずに解析するかの判定（`has_request_head`）は要求の解析（httparse）と揃える（LF だけの行の終わりも受ける。
  取りこぼすとクライアントがもう送らない要求をアイドルの期限まで待つ）。閉じる箇所は、読み捨ての印が無くても `pipelined` が
  あれば読み捨ててから閉じる（その本文がまだ送られてくる。B-626 の見直し）。
- 溜めた応答のディスクの退避ファイルは `SpillFile`（`buffering::disk_buffer`）だけが持ち、落とすと消す（FS のプールへ投げて待たない）。
  パスを持ち回って出口ごとに消さない（消し忘れた出口でファイルが残り、ディスクを埋めた。B-628 の見直し）。投げたまま待たない
  後片付け（`offload::offload_detached`）は、停止の最後に `run_server` が `offload::detached_jobs()` が 0 になるまで待つ（最長
  2 秒。待たずにプロセスが終わると列に残った削除が走らない。B-628 の見直し 2）。待つループは `server::cap_safe_sleep` で眠り、
  `runtime` には置かない（FreeBSD の capability mode では `std::thread::sleep` が panic する。`runtime` は `server` に依存しない。
  B-628 の見直し 3）。
- クライアントへ断り・エラーを書くときは、どれも `timeout(WRITE_TIMEOUT, ..)` で書く（読まないクライアントに対して書き込みが
  終わらず、記録・読み捨て・接続の解放が走らない。B-632 の見直し）。
- 要求ごとに回るフューチャの `poll`（`handle_requests`・`handle_proxy`・`proxy_http_pooled`・中継の関数）に、閉じる経路・断り・
  まれな枝のコードを展開させない。同期の関数は `#[inline(never)]`（断る・閉じる経路だけなら `#[cold]` も。`hit_leaves_body_unread`・
  `defer_body_drain`・`keep_pipelined`・`hand_back_pipelined`）にし、閉じる前の読み捨てのような長い `await` はループの外で行う
  （`CloseDrain`。ループのフューチャも小さくなる）。受け付けた要求が通らないコードでも、`poll` に展開されているとレジスタの
  割り当てが変わり、受け付けた要求の命令数が 30 前後動く（B-600 のキャッシュの当たりの数行で `handle_proxy` +31〜37。B-602 の
  見直し）。1 か所から呼ぶ `async fn` の中身も呼び出し側の `poll` に展開され得る（`read_h2c_request_body` は `handle_proxy` の
  `poll` に入っていた）。外へ出せば必ず減るのではない: レジスタの割り当ては変更の無い関数でもクレートのほかの箇所で動き、
  同じ外出しが io_uring で減って epoll で 200 増えたこともある（B-602）。両方のバックエンドで測って決める。
  呼ばれない呼び出しを 1 つ足すだけでも動く: `is_pipelining` に `&& carries_a_request(rest)` を足すと、後ろが空の要求（呼ばれない）
  で `handle_requests` の `poll` が +7 命令（`mov` が +8）になり、`#[cold]` を付けても変わらず、展開しても 5〜9 増えた。最初のバイトで
  決まる場合は呼ばない形（`match rest.first()`）で +2 に収まった（B-626 の見直し 4。B-602 の票の「5 回目の木の計測」）。
  数命令の差は、1 要求ずつの計測の中央値（同じバイナリで ±2〜8 動く）でなく、1 命令ずつ数える道具の関数ごとの値で見る。
  逆に、ループの中で毎回通る小さな手間（読み取りを数えて 16 回ごとに譲る B-612 の `drain_loop!` など）は `async fn` に括り出さない。
  呼ぶ場所が 2 つ以上あると、その `async fn` のフューチャの `poll` は別の関数のまま残り（付けた `#[inline]` は生成される `poll`
  に届かなかった）、譲らない道でも呼び出しと状態の分岐で 1 回あたり 31〜34 命令掛かった（dist）。その場に展開するマクロにする
  （定数は 1 か所に置く）と 5 命令になった（B-612 の見直し）。その手間が一部の接続だけに要るとき（譲るのはユーザー空間の TLS の
  接続だけ）は、ループの中で接続を見ず、ループの前に 1 回だけ見てループを 2 つ書き分ける（`drain_loop!` は本文を 2 回展開する）。
  要らない接続のループは手を入れる前と同じコードになり、`TcpStream` の型で畳まれる側は数えるループごと読み取りの経路から消える。
  確かめ方: 変更の前後のリリースのバイナリを `tools/perf/proxy_ab.py --threads 1 --conns 1 --proxy-load-threads 1 --load-threads 1`
  の 1 回の計測で比べ（同じバイナリの揺れは ±3 命令）、増えていたら ptrace で 1 命令ずつ数える道具で関数ごとに分ける（B-602 の票）。
- 上流の接続をプールへ戻すのは、応答を区切り（`Content-Length`・chunked の終端・本文の無い応答）まで読んだときだけ。ローカル応答・
  書き込みの失敗・上限で途中でやめた接続は戻さない（本文の残りが次の要求の応答として読まれる。B-244・B-628）。
- io_uring の実行器の規則（SQE の提出・Future の取り消し・タイマー）と、複数の I/O Future の待ち方は、
  [runtime-and-platforms.md](runtime-and-platforms.md) の「io_uring の実行器・Future の待ち方」にある。中継・静的配信の経路を
  触るときはそちらも読む。
- 上流への接続の経路を足すときは、FreeBSD の capability mode の接続ブローカー（`connect_broker`）の規則も読む
  （[security-and-ops.md](security-and-ops.md) の「サンドボックス・脆弱性検査」）。
- 切れた要求（クライアントのリセット・接続の終わり・本文の受信の期限・本文の上限の 413）は、どのプロトコルの組み合わせでも
  上流で完結させない（本文の無い・途中までの本文の完全な要求を送らない）。見出しを書いた後で切れたら、接続を捨てる
  （HTTP/1.1）かストリームを取り消す（h2c・h2 の CANCEL）（B-277）。
- HTTP/3 → HTTP/1.1 の上流（平文・TLS）へ本文を待たずに中継する要求は、本文の最初の断片まで見出しを書かないので、最初の断片の
  前で切れた（送信端が `finish` を通らずに閉じた）ら上流へは何も書かずに終える（B-616）。そのとき持っていた上流の接続は、
  生きているか（`MSG_PEEK`。平文は未読データも捨てる。TLS は届いたレコードを調べ、close_notify・上流が書いた 408 等なら捨てる。
  B-661）を確かめてからプールへ戻す（返したばかりの接続は取り出すときの確認を省かれるので、待つ間に上流が閉じた接続を
  そのまま次の要求に渡さない）。
- HTTP/3 のメインループが送る応答は、決まった応答（413・502・504）も上流の応答と同じ送り直しの状態（`head_pending`・
  `body_pending`）を通す。StreamBlocked で撃ちっ放しにしない。FIN もリセットも送らずに `resp_fin_sent` を立てない
  （送れない誤りは送信側をリセットして終える。トレーラの代わりの空の DATA + FIN も断られたときも。相手の STOP_SENDING で
  止まったストリームは quiche が相手の値でリセットするので上書きしない。B-617）。送り直しを待つ応答に期限は無い: 送れない
  ままの期限（B-487）は接続そのものが進まないときだけ打ち切り、同じ接続のほかのストリームが送り続ける間は待つ（どれが先に
  送るかは次の駆動の順。F-360）。
- HTTP/3 の応答の優先度（RFC 9218。F-360）: 要求の `priority` ヘッダ（`u`・`i`）と PRIORITY_UPDATE を読み、応答の見出しを
  その優先度で送る（`h3_send_head`。信号の無い要求は以前と同じ `send_response`）。quiche の優先度が決めるのは quiche に渡した
  後のバイトをパケットに詰める順だけで、接続の送信の枠（MAX_DATA・輻輳窓）は veil が `send_body` を呼んだ順に取られる。
  そのため `drive_proxy_streams` は、要求の urgency が 2 つ以上ある接続（`PrioLevels` のビット）では urgency の小さい順に
  表を回す（各ストリームを丸ごと駆動するのは 1 回の駆動につき 1 回）。メインループが代わりに返す決まった応答（413・502・504。
  `ProxyStream::canned`）と送り直しを待つ見出し（`head_pending`）は内部の urgency 0 として最初の回で送る（見出しは小さく、
  クライアントは応答を待っている）。urgency が 1 つだけで内部の urgency 0 の仕事も残っていない接続（優先度の信号を送らない
  接続は普通いつも）は、表を 1 回回す以前の経路のまま。`proxy_streams` へ入れる・外すのは `insert_proxy_stream`・
  `remove_proxy_stream` だけ（urgency ごとの数を一緒に動かす。表に直接 `insert`・`remove` しない）、表にあるストリームの
  `prio` を変えるのは `apply_priority_updates` だけ。信号の無い要求に費用を足さない: `PrioLevels` は信号を送った要求だけを
  数え（信号の無い要求は比較 1 回で通す）、信号のある要求の見出しの送り方（`h3_send_head_with_priority`）・送り直しを
  待つ見出しだけを送る `drive_pending_head`・見出しより前の PRIORITY_UPDATE を取り出す `take_early_priority` は
  `#[cold]`・`#[inline(never)]` の外の関数に置く。駆動は入口で `PrioLevels::bits` を 1 回見て 2 つのループの片方を回す:
  0 なら `drive_proxy_streams` の中の F-360 より前と同じループ（ストリームごとの文を足さない）、0 でなければ `#[cold]` の
  `drive_proxy_streams_by_urgency`。内部の urgency 0 の仕事のビット（`PRIO_URGENT_WORK`）は仕事を作った所が立てる:
  駆動は接続の `PrioLevels` を `drive_proxy_stream`・`drive_response_flush` へ `&mut` で渡し、上流の見出しを送り直しに
  載せた所と `park_simple_h3_error`（`canned` を立てるのはここだけ）が書く。`head_pending` を載せる・`canned` を立てる所を
  足すときは、そこでもビットを立てる（urgency ごとに回す関数の中だけで動く所は要らない。そこは回す前に下ろして数え直す）。
  1 回の駆動がストリームを見直してビットを立てる形（F-360 の 5 巡目）は、送れないストリームの数だけ毎回の駆動に費用が
  載る（epoll の `h3_proxy_54k` の +0.2% の元と読み、6 巡目で対の差の中央値が +620 から +122 になった。負荷の載った 1 回の
  計測）。成り立つこと「1 回の駆動へ来たストリームは、前の駆動から内部の urgency 0
  の仕事を持ち越していない」は、試験のビルドで 1 回の駆動の `debug_assert!` と B-617 の試験の `b617_drive` が確かめる。urgency ごとの回を信号の無い接続も
  通るループに入れると、表のストリームごとの比較と回のための値がループの間ずっと残り、信号の無い要求の命令数/要求が
  `h3_file_3b` で約 +110 増えた（F-360 の 4 巡目）。呼び元が 2 つになった `drive_proxy_stream`・`drive_request_pump`・
  `drive_response_flush` と、その中の受信（`Receiver::try_recv_inline`）・表へ入れる `insert_proxy_stream` は
  `#[inline(always)]` にする（呼び元が 2 つあると LLVM はそれを関数として残し、メインループの命令数が増える）。関数や
  呼び元を足すときは、シンボルを残した dist（`CARGO_PROFILE_DIST_STRIP=none`。命令の並びは同じ）を `nm -C --size-sort`
  で HTTP/3 の経路（`http3_server`・`http3_stream`・`quiche::h3`）に絞り、変更の前のバイナリと「関数として残った名前」の
  集まりを比べる（増えてよいのは信号のある要求だけが通る関数）。命令数は `proxy_ab.py` の `insn_per_req` で確かめる。
  信号のある要求の見出しは `send_response_with_priority` 1 回で送る（`send_response` の後に `stream_priority` を呼ぶと
  quiche が優先度を 2 回付け替え、信号のある要求が約 +400）。そのため quiche の `send_response_with_priority` は呼び元が
  2 つになり、`send_response` の中へ展開されない（信号の無い要求で約 +8）。vendoring の quiche の
  `send_response_with_priority` に `#[inline(always)]` を足す案は、`send_headers` が代わりに関数として残り、A/B で良く
  ならなかった（F-360 の 5 巡目。quiche は変えていない）。PRIORITY_UPDATE の ID は周をまたいで持たない: 表に無い
  ID（見出しがまだ届いていない要求）の値は取り出さずに quiche に残し（quiche がストリームごとに最後の値を 1 つ持つ）、
  `prio_early` を立て、見出しが届いたら `classify` が取り出す（ID を veil が持つと、見出しの無いまま閉じるストリームへの
  更新で限りなく増え、周ごとに全部を見直すことになる。見出しを受けた最大の ID は「どの要求を受けたか」の記録ではないので、
  それで「開く前」を見分けない）。`priority` の複数の行は `H3PriorityLines` で重ねる（つないだ 1 つの値と同じ結果。
  `classify` と fuzz が同じものを使う）。`partial_responses`（`classify` の直接の 4xx）は全部が内部の urgency 0 で、
  `drive_proxy_streams` より前に回る。見出しを送った後の PRIORITY_UPDATE は quiche の `stream_priority` へ veil が写す
  （`H3_URGENCY_OFFSET` = vendoring の quiche の非公開の値。ずれると試験 `f360_urgency_offset_matches_quiche` が落ちる）。
  優先度の信号は同じ接続の自分のストリームの順だけを決めるので、設定のスイッチは置かない。
- HTTP/3 の要求の本文を「終わった」として扱う前に、リセットでないかを確かめる。quiche の `poll` は、DATA フレームの途中で
  届いたリセットを Data と Finished で返す。本文が開いている要求の Finished は `request_reset_pending` で確かめ、溜める経路・
  分類前の `recv_body` の `StreamReset` はリセットとして扱う（B-648）。本文の無い要求の Finished には確かめを足さない
  （GET の命令数を増やさない）。FIN の後のリセット（本文を読み終える前）は vendoring の quiche がリセットとして返す
  （`third_party/quiche/README.veil.md` の 13。upstream は読んでいない本文を黙って捨てて「終わった」に見せる）。
- 本文の pump（`drive_request_pump`）は h3 のイベントの順に頼らない。`recv_body` の `StreamReset` は切れた本文、B-12 の
  確かめ（`stream_finished`。リセットされたストリームでも真）は `request_reset_pending` で確かめてから本文の終わりにする。
  `process_h3_events` の `poll` の繰り返しは途中で止まる（同じ束の不正な要求で接続を閉じる・`poll` の誤り）ので、リセットが
  イベントにならないまま pump が先に見ることがある。pump が見つけた切れた本文は、リセットのイベントと同じ
  `end_reset_request` で終える（送り手を `finish` せずに捨て、応答の側を閉じ、記録・メトリクスを 1 回、表から外す）。
  終え方を 2 か所に書き分けない（`b648_request_pump_treats_a_reset_as_a_cut`・`b648_reset_and_a_malformed_request_in_one_flight`）。
- HTTP/3 で要求の側がリセットされたら、応答の側も閉じる（`H3_REQUEST_INCOMPLETE`。応答の FIN を quiche へ渡し終えた要求と、
  相手の STOP_SENDING で止まった応答は閉じない〈quiche が相手の値でリセットしている〉）。表から外すだけにしない（quiche が
  ストリームを片付けず、クライアントのストリームの枠が戻らない。B-650）。veil の表に無いストリーム（見出しを処理する前に
  リセットされた要求）も閉じる。ただし応答が送り直しを待つもの（`partial_responses`）と、応答の FIN を quiche へ渡した
  もの（すぐに応えた要求。`stream_fin_written`）は閉じない（まだ送っていない・ACK を受けていない応答を切らない）。
  FIN を渡したかを quiche に尋ねるのに空の `stream_send` を使わない（ストリームの送れない印を消し、ストリームを作ることも
  ある。副作用の無い `stream_fin_written` を使う。README.veil.md の 14）。
- quiche の h3 の層がストリームごとに持つ状態（`h3::Connection` の項目・PRIORITY_UPDATE の値）を消すのに、veil の h3 の呼び出しに
  頼らない。veil が要求を終える経路の多く（要求のリセットの `end_reset_request`・`reset_after_send_error`・`reject_body_length`・
  送れない期限と本文の期限の取り消し・すぐに応えて読むのをやめた要求）はトランスポートの `stream_shutdown` だけで、h3 の送る
  関数を通らない（upstream の quiche は、h3 の送る関数が「受け取る側も終わった」ときにしか項目を消さない）。vendoring の quiche が、
  トランスポートが片付けたストリームの項目を、`poll` が `Done` を返す前（イベントの束ごとに 1 回）に消す（README.veil.md の 15。
  B-695）。veil に要求ごとの「このストリームを忘れて」を呼ばせる形にしない。quiche を更新したら quiche の `h3::tests::b695_*` と
  veil の `b695_resets_before_headers_leave_no_h3_state` で確かめる。トランスポートが片付けないストリーム（相手が自分の側を終えない、
  など）の項目は、quiche のストリームの数の上限までで止まる（片付かないストリームはクレジットを返さない）。
- クライアントのストリームのクレジット（`initial_max_streams_bidi`）は、quiche がストリームを片付けたときにだけ戻る。片付けるのは
  両方の側が終わったときで、upstream の quiche はそれを「送ったものの ACK・アプリケーションの読み・送る側の `StreamStopped`」の
  ときにしか見ない。veil が読むのをやめた（`stream_shutdown(Read)`）ストリームは、応答の FIN の ACK の後に相手が終えても
  片付くように vendoring の quiche を直した（受けた FIN・RESET_STREAM と、FIN を受けた後の `stream_shutdown(Read)` で片付ける。
  README.veil.md の 16。B-700）。veil の側で後から読む・送ることで片付けさせようとしない。要求を終える経路（読むのをやめる・
  送る側を閉じる）を足すときは、`initial_max_streams_bidi` を超える数の要求をその経路で終え、次の要求を開けること（クライアントの
  `peer_streams_left_bidi()` が戻ること）を単体試験で確かめる（`b700_stopping_an_answered_request_keeps_the_connection_usable` の形）。
  quiche を更新したら quiche の `tests::b700_*`・`h3::tests::b700_*` で確かめる。
- 相手が STOP_SENDING で止めたストリーム（応答の FIN を書いた後・届く前の取り消しを含む）は、vendoring の quiche が、こちらの
  RESET_STREAM の ACK で片付ける（FIN を書いた後に止められたものは書ける側の表に入れない。STREAM の ACK では片付けない。
  README.veil.md の 17。B-708）。veil の `handle_writable_streams` で、追跡していない書けるストリームに `stream_capacity` などを
  呼んで片付けさせない（`StreamStopped` の枝が RESET_STREAM の ACK の前に片付け、失われた RESET_STREAM が送り直されない）。試験で
  止められたストリームの様子を `stream_capacity`・`stream_writable` で確かめない（同じ枝がストリームを片付け、直す前の不具合も
  隠す）。届いたかは `stats()` の `stopped_stream_count_remote` などで見る。`StreamStopped` を一度返した止められたストリームは
  書ける側の表から外れ（`writable()` に二度は出ない）、その後の片付けで `stream_capacity()` は `InvalidStreamState`、
  `stream_send()` は `Done` になる。veil は最初の `StreamStopped` で応答を終える（2 回目の `StreamStopped` を待つ形にしない）。
  quiche を更新したら quiche の `tests::b708_*`・`h3::tests::b708_*` と veil の
  `b708_requests_stopped_before_the_response_keep_the_connection_usable` で確かめる。
- quiche へ送り直す処理を、ループの 1 周ごとにパケットを出す形にしない。送れない送信で quiche が積む制御フレーム（DATA_BLOCKED
  等）は、送ったパケットで接続がダーティに戻ってまた送り直す空回りになる（B-649。vendoring の quiche は DATA_BLOCKED を接続の
  上限ごとに 1 回にした）。送り直しの経路を足すときは、送れない間の駆動と `send()` を繰り返してもパケットが出ないことを単体試験で
  確かめる（`b649_parked_response_does_not_send_a_packet_per_retry` の形）。時々送る制御フレーム（RFC 9000 §4.1 の DATA_BLOCKED）は
  タイマーの見回り（`check_stalled_bodies`、1 秒ごと）から `rearm_data_blocked()` で積み、ループの周回からは積まない（送れない
  応答の無い接続には何も送らない。`b649_silent_blocked_client_gets_one_data_blocked_per_sweep`）。`rearm_data_blocked()` が
  確かめるのは「最後の DATA_BLOCKED から上限が動いていない（送っていないバイトを取り戻していない）・何も飛んでいない」だけで、
  今まさに接続の枠を待つかは見ないので、呼ぶ側は送れない応答があるときだけ呼ぶ。`tx_data == max_tx_data` を条件に足さない
  （枠より大きい見出しで止まった応答は、枠が少し残ったまま止まる）。
- 相手が要求ごとに起こせる送信の誤り（quiche の `StreamStopped`）は `debug!`、それ以外の送信の誤りは `log_throttled!` で出す
  （`log_h3_send_error`。要求ごとの `warn!` にしない。B-642）。
- HTTP/3 の応答の見出しの送り直しは、最初の `fin`（本文の無い応答は HEADERS で閉じる）と `own_server`（ルートが `Server` を
  消すなら veil の `server` も付けない）を持ったまま送る（B-618）。
- メッシュの上流の選択（`mesh::upstream::pick`）は、どの方式（LEAST_REQUEST・RANDOM・ROUND_ROBIN・一貫性ハッシュ）でも、使える
  （外れ値検出で外れていない・再試行の `exclude` に無い）エンドポイントがある間は、使えないものを返さない。全部使えないときだけ
  1 つを返す（パニック）。最初の選びが使えないときの選び直しは、使えるものの中から選ぶ（カウンタの続いた値で試し直す形は、
  重みの大きいエンドポイントの範囲に留まる。Linkerd の重みは全部 10000）。選び方・重みを変える試験は、重みの違い（10000 を
  含む）・エンドポイントの並びの両方の順・ラウンドロビンの位置の範囲を回す（重みが全部 1 の試験では見えない。B-710）。
- メッシュの上流の `Picked`: `begin` を呼んだら、要求の終わりにちょうど 1 回、上流が答えた・上流の側で失敗したなら
  `end(5xx, ゲートウェイ)`、上流の答えが無い（下流の本文の誤りなど）なら `abandon()` を呼ぶ。上流が答えた後に客が切れた・
  ローカル応答に替わったときも、上流の状態で `end` を呼ぶ。クライアントの側で終わった本文（途中で閉じた・止まった・リセットした・
  形の誤り）は `abandon()`、上流へ書けなかったのは `end(false, true)` で、1 つの `io::Error` にまとめない。長さの食い違いは、全部
  書けたときにだけ見る（B-755）。`end(false, false)` は「上流の成功」だけに使う（Linkerd の形の探りなら、
  壊れたエンドポイントを戻してしまう）。探りは Drop で返る（B-728）。
- メッシュが転送の段で自分で作る応答（400・408・503・504 など）は、必ず `Forward::local_reply`（HTTP/2 は `local_after_filters`）に通し、
  `out.status` に返った後の値を入れる。`Picked` の結果は、フィルタが替える前の上流の結果で決める（B-646・B-755）。
- 外れ値検出の状態（`EndpointState`）は、外していないエンドポイントの選択では外れの 1 語の読みと 0 との比べだけ（時計を読まない）、
  成功の終わりでは数えが 0 でないときだけ書く。この形を崩す変更（選ぶたびに時計を読む・成功のたびに共有の語を書く）をしない。外す・
  戻す・探りの取り合いは `#[cold]` の関数で `compare_exchange` を使い、ロックを足さない（B-728）。
- 外れ値検出は参照のプロキシの意味に合わせ、参照のコードを読んで確かめてから直す（B-733 は、最初に Envoy の上限の振る舞いを逆に
  読んでいた）。読む・読まないフィールドの表は B-728 のチケットにあり、読み始めたら表を直す。試験は `upstream::clock_ms` の時計を
  渡し（`TestClock`）、`sleep` しない（B-728・B-733）。
- メッシュのルートの期限は `src/mesh/limits.rs` だけで数える。上流の失敗に数えるのは、その上流だけに時間を与えて切れたと言える
  ときだけ: 応答の窓（要求を送り終えてから）はその試行で始めたとき、全体の上限（要求の始まりから）は最初の試行で、転送の始まりに
  要求が全部届いていたか、上限の 1/8 までに送り終えたとき。要求を送っている間に切れたものは数えない（上流が早い応答を書いて読むのを
  やめた場合〈B-778〉と、HTTP/2 の接続の送信ウィンドウをほかの要求が使い切った場合を分けられない）（B-777）。
- 上流への本文の送りの失敗は、それだけで要求の結果にしない。届いている応答を先に見る（上限つき）。読み残した下流は、
  応答を書いた後に読み捨ててから閉じる（すぐ閉じると RST で未送の応答が捨てられる）（B-778）。
- 本文の段の止まりの上限は、進みでなく起床の回数を見る。書ける通知はまとめて届くので、短くすると遅くても読んでいる上流を切る。
  クライアントを待った時間の在る区切りは止まりとしない（B-777）。
- Envoy として動くメッシュの準備（`/ready`・`server.state`）は、受け入れた受け口・クラスタが参照する SDS の秘密が届くか、参照の
  `initial_fetch_timeout`（無ければ 15 秒、0 は上限なし）が過ぎるまで LIVE にしない。一度 LIVE になったら戻らない。拒否した秘密は
  届いていないものとして待つ（Envoy は待つのをやめる。わざと違える）。変換で SDS の秘密を参照する箇所を足すときは
  `sds::want` でなく `sds::reference`（`SdsSecretConfig` ごと）を呼ぶ（準備の判定が参照を知らないと、秘密の無いまま LIVE に
  なる）。判定は制御のスレッドと管理の API だけで、データプレーンは見ない（B-706）。
- Proxy-Wasm の応答ヘッダの段に `end_of_stream = false` を渡すのは、その後に応答本文の段を**必ず**呼ぶ所だけ（B-758。偽を渡して
  本文の段を呼ばないと、本文を待つ Pause を返したフィルタを黙って通す）。経路は応答ごとに決め、エンジンはモジュールごとに
  `allow_response_body_read` の無いモジュールへは真を渡す（本文の段が呼ばれないので、偽を受けて Pause すると 503）。
  渡す所と呼ぶ所は 1 つの分岐の中で続ける
  （`send_wasm_filtered`・`send_h2c_wasm_filtered`・`h2_wasm_filter_response`・HTTP/3 の溜める経路）。順はどの経路でも
  ヘッダの段 → 本文の段 → 圧縮 → 長さ。真偽は const generic（`BODY_PHASE`）で渡し、Wasm の無いルートに引数・分岐を足さない。
- Proxy-Wasm のプロパティ（接続のアドレス・要求の大きさ・応答の出どころ）の値は、Wasm のルートの分岐の内側だけで作る。
  Wasm の無いルートには保存・分岐・時刻の読み取り・syscall・確保を 1 つも足さない。自分の側のアドレスは HTTP/1.1・HTTP/2 では接続ごとに
  最初に要ったとき 1 回だけ `getsockname` し（受理のたびに読まない）、HTTP/3 はワーカーの bind のアドレスを使う。応答の出どころは
  応答の段の補助関数の定数の型引数（`UPSTREAM`）で呼び出し元が決め、実行時の判定を足さない。HTTP/1.1 の接続のループ
  （`handle_requests`）のような巨大な関数に Wasm のルートだけの処理を書き足すときは、インライン化しない別の関数に出す（ループの中に
  書くと Wasm の無いルートの経路のコード生成まで変わり、epoll のビルドで Wasm の無い要求の命令数が要求あたり 65〜150 増えた）。
  HTTP/2 の接続のループ（`handle_http2_requests_with`）には、接続ごとの値の作成と後始末（`Drop` の守り）・新しい引数を足さない
  （呼ぶ側で作って参照で渡す。足した版はループのレジスタの割り当てとブロックの並びが変わり、`--profile dist` でも Wasm の無い要求が
  要求あたり約 26 命令増えた）。Wasm の無いルートの計測は `full` と `full,epoll` の両方で取る（B-562・B-563・B-564）。
- Proxy-Wasm の属性のためだけに要求ごとに作る値（接続の両端・要求の大きさ・応答の出どころ）は、ルートのモジュールが
  `allowed_properties` で読める属性の群（`wasm::attr_group`）の分だけ作る。群は設定のロードでルートのモジュールの並び
  （`ModuleList`）に 1 回だけ求めて置き、要求の経路は要求の並びを作るときに 1 回読んで分岐する（既定の `allowed_properties = []`
  ではどれも作らない。読めないプロパティは NotFound なので、作らなくてもフィルタからは見分けられない）。群の判定
  （`ModuleCapabilities::attr_groups`）は読むときの照合（`is_property_allowed`）と同じ関数で決め、新しい属性で要求ごとの費用が
  掛かるものは群に入れる（照合は `#[inline(always)]`: 設定のロードの呼び出し元が増えて読む関数の外に出ると、読むたびに費用が
  増えた）。接続の値（`ConnAddrs`）は接続ごとに 1 つ作って参照で持ち、要求ごとに写さない。群の無いルートの経路は
  前と同じ形に保つ: 要求の属性（`RequestInfo`）は base と同じ大きさに保ち、群の値は外に持つ（段ごとに写す値を広げない）。
  各プロトコルは群の無いルートでは前と同じ値だけを置き、群のあるルートだけインライン化しない関数を呼ぶ（全部をその関数に出すと、
  読まないフィルタでも呼び出しと引数の受け渡しを払う）。要求の並びの群の値は群のあるルートでだけ置き、戻すのも群のあるときだけに
  する。context（モジュールのインスタンスごとに使い回す）の群の値は戻さず、群のあるルートは段の始まりに必ず置き直し、読むときに
  要求の属性の群を見る（戻すと群の無いルートも段ごとに比較を払う）。群は新しい設定のルートの並びにあるので、
  `allowed_properties` を変えたリロードはリロードの後の要求から効く（B-562・B-563・B-564）。
- フィルタが読む値の形は Envoy v1.36.0 に合わせる（アドレスは `ip:port`・IPv6 は `[ip]:port`、int・duration は 8 バイトの LE、
  `send_local_response` の details は空白 6 種を `_` に置き換える）。新しいプロパティは `KNOWN_PROPERTIES` と
  `allowed_properties` の両方の試験に足し、ガイド（英日）の「Property Values」の表を直す（B-562・B-564）。
- 接続の両端（`wasm::ConnAddrs`）は `ConnAddrs::new`・`ConnAddrs::accepted` だけで作る（IPv4 射影の両端を IPv4 にし、
  Unix ドメインソケットの接続はソケットの名前の pipe にする。Envoy の形）。Proxy-Wasm の段のうち要求に属するもの（トレーラの
  段も）は要求の並び（`RequestSessions`）で context を開き、ほかの段と同じ要求の値を読ませる。`LocalResponse` は段の呼び出し
  ごとに写すので値を足さない（details の 1 語の箱で、読まないフィルタの要求が約 41 命令増えた）。要求の値はセッションの context
  か要求の並びに置く（B-562・B-564）。
- 応答の本文の有無（とその枠付け）は、**クライアントが送ったメソッド**（Wasm のフィルタが `:method` を書き換える前の値）と
  ステータスで決める。HEAD への応答・204・304 はヘッダで終え（HTTP/1.1 は chunked も終端も書かない。HTTP/2 は HEADERS に
  END_STREAM）、上流が付けた本文は送らない。上流の応答を区切るのは上流へ送ったメソッドなので、両方を別に持つ（フィルタが GET を
  HEAD に替えれば上流は本文を返さず、クライアントへは長さ 0 の本文で返す）。メッシュのローカル応答の書き手（B-701）と中継の 4 経路
  （HTTP/1.1 の `forward`・`forward_to_h2`、HTTP/2 の `forward`・`to_h1`）がこの規則で、経路を足すときは HEAD・204・304・
  メソッドの書き換えを、キープアライブの接続で応答を厳密に区切る読み手（`mesh::testing::h1_exchange`）で試す（B-722・B-723）。
  本文を持たない応答はヘッダを書いたら終え、上流のストリームの残り（DATA・トレーラ・RST_STREAM）を待たない（流し続ける上流で
  クライアントの接続が止まる。B-723 の R8-1）。HTTP/2 のクライアントの試験はフレームの単位で読む（`mesh::testing::h2_frames`。
  多重化の層を通す読み手は空の DATA を渡さず、END_STREAM の場所を見分けられない）。
  上流へ `HEAD` を送った要求（フィルタが `GET` を替えた）への応答も本文を持たない。4 つの中継のどれも、上流の終わりを待たずに
  ヘッダで終える（HTTP/2 のクライアントへは `content-length` を外して END_STREAM の付いた HEADERS、HTTP/1.1 のクライアントへは
  `content-length: 0`）。304 の `content-length`（表現の大きさ）は 4 つのどれも上流の値を残す。
- 204・304 の本文はどのプロトコルでも送らない（HTTP/2・HTTP/3 も END_STREAM のヘッダで終える）。固定応答（`Respond`・フォルトの
  中断）は読み込みで本文を捨てる（B-737）。
- 最後の応答として送るローカル応答のステータスは 200〜599（1xx は中間の応答の経路だけ）。Proxy-Wasm の `send_local_response` は
  範囲の外を 500 にし、xDS の `direct_response`・フォルトの注入の abort は拒否し、Linkerd の FailureInjector は 200 未満を 500 に
  する（B-725）。設定の `Respond` の `status`・`abort_status` も 200〜599 の外を読み込みで拒否する（B-738）。ステータスの生産者を
  足すときは B-738 の表に足し、範囲を決める（ハンドラだけは未検査）。プラグインのローカル応答のヘッダは、ヘッダの表に書くときと
  同じ検査（名前が token・値に CR・LF・NUL が無い・疑似ヘッダは許さない）を通ったものだけを書く（B-724）。値は前後の SP・HTAB を
  除き、HTAB 以外の制御文字のある組は捨てる（B-745）。
- ローカル応答の枠付けは書き手が送る本文から決める。ホスト（`local_response_headers`）が `content-length`・`transfer-encoding`・
  `keep-alive`・`proxy-connection`・`upgrade`・`te`・`trailer`・`connection` を 1 か所で捨て、`connection` の token `close` だけを
  `LocalResponse::close`（閉じる求め）として残す。HTTP/1.1 の書き手は `Connection: close` を書いて応答の後に閉じ、HTTP/2・HTTP/3
  は見ない。書き手でモジュールの値を探さない（B-736）。転送する要求・応答のヘッダの表の操作の規則は次の項（B-746）。
- Proxy-Wasm のフィルタが転送する要求・応答の枠付けと接続の扱いは、ホストが決める。守りは、エンジンが context からヘッダの表を取り戻す
  1 か所（`HttpContext::take_request_headers`・`take_response_headers`）で、書き手ごとに直さない。表を取り戻す所を足すときは
  `mem::take` を直に書かず、この 2 つを使う。対象の名前を足すのは `context::is_framing_name` だけ。効かせる書き込みは、応答の
  `connection: close`（閉じる求め）・要求の `upgrade` を消すこと・要求の `te: trailers` の 3 つ（B-746）。
- `handle_requests`（HTTP/1.1 の要求のループ）に、機能の誤りの応答を書く `.await` を足さない。結果を既にある枝の形（ローカル応答）に
  替える同期の `#[cold]` の関数に出す（B-746）。
- 要求ごとの控えを使い回す構造（`HttpContext`・`RequestSessions`）に足したら、空へ戻す所・表を置き直す所のすべてで捨て、後始末を
  外した変異で赤になる試験を置く（残すと、次の要求に別の要求のヘッダが見える。B-746 の変異 2 で実際に見えた）。
- HTTP/1.1 のアップグレードの要求は、本文の後ろを切り分けずに持っている。後から普通の要求に戻す経路は、先に `split_after_body` で
  切り分ける（切らないと、後ろの次の要求を経路と検査を通さずに上流へ渡す。B-746）。

## プロトコル準拠・vendoring の差分

- HTTP/3 のリクエストは `h3_check_field_section` で RFC 9114 §4.3.1 を検査する（quiche の h3 層は検査しない。B-100）。
  vendoring 版 quiche の差分（STREAM 詰め合わせ・予約ビット検査・rlib のみ・パケット番号を飛ばす頻度・片付けたストリームの ID を範囲で持つ・セッションの時計・DATA_BLOCKED を接続の上限ごとに 1 回・FIN の後のリセットをリセットとして返す・送信の側に FIN を書いたかを副作用なしに尋ねる・トランスポートが片付けたストリームの h3 の項目を消す・読むのをやめたストリームを受け取る側が後で終わったときに片付ける・相手が止めたストリームを RESET_STREAM の ACK で片付ける）は `third_party/quiche/README.veil.md`。
- 不正なプリフェースや拒否する接続は、未読データを残して close しない（RST になり相手は GOAWAY を読めない）。
  送信側を閉じて上限付きで読み捨ててから閉じる（B-102）。
- 平文のリスナーの判別は、要求行の形（メソッドのトークン SP 要求先 SP `HTTP/1.`）に見えている分が合うものだけを HTTP/1.1 とし、
  それ以外は h2c の不正なプリフェースとして GOAWAY(PROTOCOL_ERROR) で閉じる（トークン + SP だけで決めると h2spec 3.5/2 に 400 を返す。B-503）。
- ヘルスチェックの HTTP/2 クライアント（`grpc_health_check_over_h2`）は完結した応答だけで判定し、応答のストリームが終わった後のフレームは使わない。
  完結した応答の後の RST_STREAM(NO_ERROR) は「要求の残りは送らなくてよい」という合法の合図（RFC 9113 8.1.1。`h2` クレートも送る）で、不健全の根拠にしない。
  応答の前の RST_STREAM・GOAWAY は不健全（B-596）。
