# HTTP/2・HTTP/3・WebSocket

[← ドキュメント目次](README.md) · [English](../protocols.md)

## HTTP/2サポート

HTTP/2（RFC 7540）をTLS ALPNネゴシエーションによりサポートします。

### 特徴

| 項目 | 効果 |
|------|------|
| ストリーム多重化 | 単一接続で複数リクエストを並列処理 |
| HPACKヘッダー圧縮 | ヘッダーオーバーヘッドを大幅削減。デコードは符号化表の線形探索ではなく **4-bit LUT 状態機械**（256 状態 × 16 peek、16 KiB・L1 常駐のパック表）。EOS パディングを検査し、不正な入力でも panic しません |
| フロー制御 | ストリーム・コネクションレベルの制御 |

サーバープッシュは実装していません（`PUSH_PROMISE` を送らず、`SETTINGS_ENABLE_PUSH` は 0 を広告します。主要なブラウザも
プッシュを外しています）。

### 要求と応答のストリーミング

- **応答**: 圧縮しない応答は、上流の本文が届くのに合わせて DATA フレームでクライアントへ転送します（`Content-Length` も
  `Transfer-Encoding: chunked` も同じです）。DATA フレームは接続とストリームのフロー制御ウィンドウに従うので、遅いクライアントには
  上流の読み取りが追従して遅くなり、メモリは本文の大きさに比例して増えません。
- **アップロード**: `Proxy` ルートで `buffering` が `full` 以外（gRPC は `full` を無視します）、Proxy-Wasm のモジュールが無く、
  プロキシのキャッシュの対象でない要求は、HEADERS が届いた時点で上流へ接続し、本文を溜めずに転送します。HTTP/1.1 の上流へは
  `Transfer-Encoding: chunked` で、h2c の上流と HTTP/2 を選んだ HTTPS の上流へは多重化した接続のストリームで全二重に転送します。
  gRPC を溜めずに転送するのは、上流のグループのどのサーバも HTTP/2 で話すとき（h2c か、`http2` が `"off"` でない HTTPS）だけで、
  それ以外は溜めてから処理します。受信ウィンドウは、データを上流へ渡した分だけ補充するので、遅い上流はクライアントを絞ります。
  `max_request_body_size` は転送の途中でも検査します（413 と `RST_STREAM`）。それ以外の要求は溜めてから処理します。
- **並行処理**: 1 つの接続の要求は並行に処理するので、遅い上流の応答が 1 つあっても、同じ接続の他のストリームは止まりません。

### 有効化

```bash
# HTTP/2フィーチャー付きでビルド
cargo build --release --features http2
```

```toml
# config.toml
[server]
listen = "0.0.0.0:443"
http2_enabled = true  # HTTP/2を有効化（ALPN h2）
```

### 詳細設定

`[http2]` セクションでHTTP/2プロトコルの詳細パラメータを設定できます：

```toml
[http2]
# HPACK動的テーブルサイズ（デフォルト: 65536）
header_table_size = 65536

# 同時ストリーム数（デフォルト: 256）
max_concurrent_streams = 256

# ストリームウィンドウサイズ（デフォルト: 1048576 = 1MB）
initial_window_size = 1048576

# 最大フレームサイズ（デフォルト: 65536）
max_frame_size = 65536

# 最大ヘッダーリストサイズ（デフォルト: 65536）
max_header_list_size = 65536

# 要求の本文を受けるコネクションウィンドウサイズ（デフォルト: 10485760 = 10MB、範囲: 65535〜2147483647）。
# initial_window_size の数倍にする（遅いアップロード 1 本でほかのアップロードが止まらないように）
connection_window_size = 10485760
```

### DoS対策

HTTP/2 DoS攻撃対策はデフォルトで有効です。`[http2]` セクションで設定できます：

| 攻撃 | CVE | 設定項目 | デフォルト |
|------|-----|----------|-----------|
| Rapid Reset | CVE-2023-44487 | `max_rst_stream_per_second` | 100 |
| CONTINUATION Flood | CVE-2024-24786 | `max_continuation_frames` | 10 |
| 制御フレームフラッド | - | `max_control_frames_per_second` | 500 |
| HPACK Bomb | - | `max_header_block_size` | 65536 |
| Slow Loris | - | `stream_idle_timeout_secs` | 60 |

```toml
[http2]
# RST_STREAMレート制限（1秒あたり）
# Rapid Reset攻撃対策 (CVE-2023-44487)
max_rst_stream_per_second = 100

# 制御フレームレート制限（1秒あたり）
# PING/SETTINGSフラッド対策
max_control_frames_per_second = 500

# CONTINUATIONフレーム制限（ヘッダーブロックあたり）
# CONTINUATION Flood対策 (CVE-2024-24786)
max_continuation_frames = 10

# 最大ヘッダーブロックサイズ（バイト）
# HPACK Bomb対策
max_header_block_size = 65536

# ストリームアイドルタイムアウト（秒）
# Slow Loris対策（0で無効化）
stream_idle_timeout_secs = 60
```

制限を超過した場合、サーバーは `ENHANCE_YOUR_CALM` (0xb) エラーで応答し、接続を閉じます。

ストリーム単位で断るヘッダブロック（同時ストリーム数の超過・veil がリセット済みのストリーム・不正な優先度）も、
ストリームをリセットする前に HPACK で読みます（同じ接続の後の要求をクライアントと同じ動的表で読むため）。
読めないブロック（`max_header_block_size` の超過、断るストリームで `CONTINUATION` へ続くもの）は接続を閉じます。

要求本文が届かなくなったストリームは、ルートの `[route.security] client_body_timeout_secs`（既定 30 秒）の間本文を受け取らなければ
（応答を始めるまで）`RST_STREAM(CANCEL)` で打ち切ります。`stream_idle_timeout_secs` はルートの設定の無いストリーム（どのルートにも
当たらなかった要求、最後の CONTINUATION が届かないヘッダなど）の上限です。確かめるのは受信中のストリームがある接続ごとに 1 秒に 1 回です。HTTP/3 もルートの
`client_body_timeout_secs` を同じに使い、`H3_REQUEST_CANCELLED` でストリームを打ち切ります。

クライアントが受け取らなくなった応答も、HTTP/1.1 の書き込みの時間切れと同じように打ち切ります。クライアントが接続を読まなくなり、
ソケットへの書き込みが進まなければ、30〜60 秒（`WRITE_TIMEOUT`）で接続を閉じます。接続は生かしたままフロー制御のクレジット
（`WINDOW_UPDATE`）を出さなくなった場合は、応答を送れないストリームが 30 秒（`mode = "full"` で応答を溜めるルートは
`[route.buffering] client_write_timeout_secs`）進まなければ `RST_STREAM(CANCEL)` でリセットします。WebSocket のトンネル
（拡張 CONNECT）も同じです。自分のウィンドウは残っていて接続のクレジットを待つだけのストリームは、接続のほかのストリームが
進んでいる間はリセットしません（遅いクライアントが並行に取る応答を打ち切らない）。確かめるのは同じ 1 秒ごとの見回りで、
送れないストリームがある間だけです。リセットしたストリームは
中継していた上流の接続を放します。HTTP/3 もクライアントが `MAX_STREAM_DATA`・`MAX_DATA` を出さなくなったストリームを同じに扱い、
`H3_REQUEST_CANCELLED` で打ち切ります（何も返さなくなったクライアントは QUIC のアイドルの時間切れ `[http3] max_idle_timeout` で閉じます）。

HTTP/1.1 は `client_write_timeout_secs` の数え方が違います。「進みの無い時間」ではなく、溜めた本文の全部を書き終えるまでの
時間の上限です（[バッファリング制御](compression-cache.md#バッファリング制御)を参照）。

### HTTP/1.1フォールバック

HTTP/2をサポートしないクライアントは自動的にHTTP/1.1にフォールバックします。

### H2C (HTTP/2 Cleartext) サーバー

VeilはH2C（HTTP/2 Cleartext、Prior Knowledgeモード）サーバーとしても動作できます。TLSなしでHTTP/2接続を受け付けます。
h2c と平文 HTTP/1.1 は平文リスナー `[server].listen_cleartext` で受け、プロトコル検出で判別します。

#### 特徴

- **Prior Knowledgeモード**: RFC 7540 Section 3.4に準拠したH2C接続
- **プロトコル自動検出**: 平文リスナーで h2c と平文 HTTP/1.1 を自動判別（TLS は別リスナー `listen`）
- **内部ネットワーク向け**: 平文通信のため、本番環境では内部ネットワークでのみ使用を推奨

#### 有効化

```bash
# HTTP/2フィーチャー付きでビルド
cargo build --release --features http2
```

```toml
# config.toml
[server]
listen_cleartext = "0.0.0.0:8080"   # 平文: HTTP/1.1 + h2c
enable_secure_redirect = false      # 平文で配信する（既定は HTTPS への 301 で、`listen` が要る）
# allow_http = true                 # 平文 HTTP/1.1 を受ける（false なら 426）
# allow_h2c = true                  # h2c を受ける（false なら GOAWAY）
```

#### 使用方法

```bash
# curlでH2C接続をテスト
curl --http2-prior-knowledge http://localhost:8080/
```

#### 注意事項

- `--features http2` でビルドする必要があります
- **TLS リスナー（`[server].listen`）は平文を受け付けません**。h2c / 平文 HTTP/1.1 は別ポートの
  `listen_cleartext` で受けます（`listen` を書かなければ平文専用サーバで、`[tls]` も不要）
- 平文通信のため、本番環境では内部ネットワークでのみ使用を推奨
- ALPNネゴシエーションは行われません（Prior Knowledgeモード）
- プロトコル検出は接続開始時の最初の数バイトを確認して行われます
- 規則と移行表は[リスナー](configuration.md#リスナーlisten-と-listen_cleartext)を参照
- 1 つのプロセスで TLS と平文のリスナーを複数動かす（例: HTTP/1.1 だけの TLS、h2c だけ、HTTP/2 + HTTP/3 を別ポートで）には
  `[[listener]]` を使います。`http2`・`http3`・`allow_http`・`allow_h2c` はリスナーごとに設定します。
  [複数のリスナー](configuration.md#複数のリスナーlistener)を参照

## HTTP/3サポート

HTTP/3（RFC 9114）をQUIC/UDPベースでサポートします。Cloudflare製の[quiche](https://github.com/cloudflare/quiche)を使用。

### 特徴

| 項目 | 効果 |
|------|------|
| 1-RTT の接続確立 | QUIC はトランスポートと TLS のハンドシェイクを 1 往復にまとめます。0-RTT のデータは受け取るが、要求はハンドシェイクの完了後に処理する（再送攻撃を受けない） |
| Head-of-Lineブロッキング解消 | パケットロスが他ストリームに影響しない |
| NAT の付け替え | クライアントのポートが変わっても接続を続けます。別の IP へは移りません（`disable_active_migration` を送り、ハンドシェイクした IP 以外から届いたパケットは捨てます。IP で見る検査（`blocked_ips`・`allowed_ips`・`source_ip`・レート制限・`X-Forwarded-For`）は常に要求を送っているアドレスを見ます）。ネットワークを替えたクライアントは新しい接続を開きます |
| GSO/GRO最適化 | 高パフォーマンスUDP処理（UDP_SEGMENT / UDP_GRO） |
| 輻輳制御・ペーシング | `[http3]`（`cc_algorithm`・`pacing`・`hystart` 等）で設定。既定は cubic + ペーシング |
| TLS の設定 | `[tls] cipher_suites`（その TLS 1.3 の名前）・`session_resumption`・`tls13_tickets` は HTTP/3 にも効きます。セッションチケットの鍵は全部の HTTP/3 のワーカーで共有します（[TLS](tls.md#暗号スイートと-http3) 参照） |
| クライアント証明書 | `[tls] client_auth` は HTTP/3 にも効きます。ハンドシェイクの直後、要求を読む前に TCP と同じ規則で確かめます（[TLS](tls.md#クライアント証明書を要求する) 参照） |
| 楽観的 ACK の検出 | 輻輳窓が前回確かめた窓の 2 倍になるたびにパケット番号を 1 つ飛ばし、クライアントがその番号を ACK したら接続を閉じる（`[http3] skip_packet_numbers`、既定 `"on_growth"`） |
| io_uring のパイプライン化した UDP I/O | 受信・送信のホットパスはパイプライン化した `IORING_OP_RECVMSG`/`IORING_OP_SENDMSG`（バッチ幅は `mmsg_batch_size`、既定 64）。ホットパスで libc の `recvmmsg`/`sendmmsg` を使わない |

### ストリーミングと上流の接続

- **ストリーミング**: `Proxy` ルートの上流が HTTP/1.1（平文・TLS）、h2c、HTTP/2 を選んだ HTTPS のどれかで、`buffering` が `full` ではなく
  （gRPC は `full` を無視します）、Proxy-Wasm のモジュールが掛からず、セキュリティの検査を通る要求は、双方向にストリーミングします。
  遅いクライアントは上流の読み取りを、遅い上流は要求の本文の受信を止めるので、メモリは本文の大きさに比例して増えません。圧縮の対象に
  なる応答は溜めてから圧縮します。
- **HTTP/2 の上流**（h2c と、HTTP/2 を選んだ HTTPS。HTTP/2・HTTP/3 のフロントエンド）: 要求は多重化した上流接続にストリームを開き、
  全二重で中継するので、クライアントストリーミングと双方向の gRPC が使えます。gRPC のトレーラは HTTP/3・HTTP/2 のトレーラになり、
  トレーラだけの応答は 1 つの HEADERS のままです。
- **溜める要求**: 静的ファイル・メトリクス・Proxy-Wasm のモジュールがあるルート・`buffering = "full"` と、上流のグループに HTTP/2 で
  話さないサーバ（h2c でも、`http2` が `"off"` でない HTTPS でもないもの）がある gRPC は、溜めてから処理します。ワーカーの他の接続を
  止めないので、遅い上流・ファイルの読み取り・Wasm の呼び出しの影響はその要求だけです。
- **上流のキープアライブ**: HTTP/3 のワーカーから上流への HTTP/1.1 接続（平文・TLS、ストリーミングも溜める経路も）はワーカーごとに
  プールします。`[security] max_idle_connections_per_host` と `idle_connection_timeout_secs` が効き、アイドルの接続は再利用の前に
  生存を確かめます（HTTP/1.1・HTTP/2 と同じです）。

### 応答の優先度

veil は HTTP/3 の要求の優先度（RFC 9218、Extensible Prioritization Scheme for HTTP）に従います。

- **信号**: 要求の `priority` ヘッダ（`u` = urgency 0〜7。小さいほど先。既定 3。`i` = incremental）と、制御ストリームの
  PRIORITY_UPDATE フレームです。PRIORITY_UPDATE はヘッダの値を置き換えます（要求そのものより先に届いても効きます）。知らない
  パラメータは無視し、範囲の外・別の型の urgency は既定として扱い、Structured Fields の Dictionary として読めない値は値ごと
  無視します。
- **効果**: 接続が一度に全部を送れないとき（クライアントのフロー制御の窓や輻輳窓が一杯のとき）、urgency の小さい応答が次に空いた
  枠を先に使い、quiche もそのバイトを先にパケットへ詰めます。同じ urgency の中では、原則として
  incremental でない応答を先に、incremental な応答は帯域を分け合って送ります。incremental でない応答どうしに veil は順を
  付けません（枠が足りないとき、先に渡した応答が空いた枠を全部使うことがあります）。veil が自分で返す小さなエラー応答
  （502・413 など）と、枠を待っている応答の見出しは、同じ接続の応答の本文より先に送ります。
- **スイッチはありません**: 優先度は要求したクライアント自身のストリームの順を、その接続の中で決めるだけなので、止める設定は
  置いていません。優先度の信号の無い要求は urgency 3 で、本文の長さで分けます。
  64 KiB までの応答は incremental でない応答として先に、それより長く、送り切るのに時間のかかる応答は（静的ファイルでも
  上流からの応答でも）incremental な応答として帯域を分け合って送ります（一度に送り出せた応答は分け合いの対象になりません）。
  長さの分からない応答は、64 KiB を超えて送った所から長い応答として扱います。`u=3` を明示した要求は信号の在る要求で、
  長さに依らず incremental でない応答として送ります。上流の応答の `priority` ヘッダとの
  合成（RFC 9218 §8）と、HTTP/2 の優先度は扱いません。

### 有効化

```bash
# HTTP/3フィーチャー付きでビルド
cargo build --release --features http3
```

```toml
# config.toml
[server]
listen = "0.0.0.0:443"

[http3]
enabled = true  # HTTP/3を有効化（QUIC/UDP）。listen と同じアドレスで起動。`listen` と [tls] が必要
```

`[http3] enabled` は `[server].listen` に効きます。`[[listener]]` はそれぞれの `http3 = true` で HTTP/3 を有効にします
（UDP は同じアドレス、または `http3_listen`）。その他の `[http3]` のキーはすべての HTTP/3 リスナーに効き、`Alt-Svc` は
最初のものを広告します。[複数のリスナー](configuration.md#複数のリスナーlistener)を参照。

### 詳細設定

`[http3]` セクションでHTTP/3（QUIC）プロトコルの詳細パラメータを設定できます：

```toml
[http3]
# HTTP/3リッスンアドレス（UDP、未指定時はserver.listenと同じ）
listen = "0.0.0.0:443"

# 最大アイドルタイムアウト（ミリ秒、デフォルト: 30000）
max_idle_timeout = 30000

# 最大UDPペイロードサイズ。経路 MTU の探索の上限（デフォルト: 1452）
max_udp_payload_size = 1452

# 初期最大データサイズ（コネクション全体、デフォルト: 10000000）
initial_max_data = 10000000

# 初期最大ストリームデータサイズ（双方向ローカル、デフォルト: 1000000）
initial_max_stream_data_bidi_local = 1000000

# 初期最大ストリームデータサイズ（双方向リモート、デフォルト: 1000000）
initial_max_stream_data_bidi_remote = 1000000

# 初期最大ストリームデータサイズ（単方向、デフォルト: 1000000）
initial_max_stream_data_uni = 1000000

# 初期最大双方向ストリーム数（デフォルト: 100）
initial_max_streams_bidi = 100

# 初期最大単方向ストリーム数（デフォルト: 100）
initial_max_streams_uni = 100

# GSO/GRO最適化（UDPパフォーマンス最適化）
# GSO (Generic Segmentation Offload) / GRO (Generic Receive Offload) は
# カーネルレベルでUDPパケットの送受信を効率化する機能です。
#
# 効果:
#   - 送信(GSO): 同一宛先・同一サイズの QUIC パケットを連結し 1 回の sendmsg(UDP_SEGMENT) で送出
#   - 受信(GRO): 同一フローの複数データグラムを 1 回の recvmsg で集約受信
#   - システムコール回数の削減・CPU使用率の低減
#   - HTTP/3 受信ループは単一バッファを再利用し、GRO セグメントをスライスのまま quiche へ
#     渡すため、データグラム毎のヒープ確保とコピーを排除（ゼロコピー受信）。非対応カーネルでは
#     単発データグラム送受信に自動フォールバック。
#   - 本設定と独立に、HTTP/3 データプレーンは複数データグラム（異なる接続宛も含む）を常にまとめて
#     送受信する。既定のバックエンドでは io_uring の op をパイプライン化し、受信は空のソケットで待つ
#     IORING_OP_RECVMSG 1 本と、溜まったデータグラムを掻き出す非ブロッキングの RECVMSG 最大
#     `mmsg_batch_size` - 1 本、送信は 1 回の io_uring_enter に複数の IORING_OP_SENDMSG を積む
#     （バッチ幅 = mmsg_batch_size、既定 64）。reactor ビルドと io_uring のパイプラインを
#     無効にしたとき（VEIL_H3_MULTISHOT=0）は、1 スイープあたり 1 回の recvmmsg(2)/sendmmsg(2) に
#     まとめる。コンテナ実行時は、このフォールバックと DNS の解決のために seccomp 許可リストに
#     recvmmsg/sendmmsg が必要（docker/assets/security/seccomp.json は対応済み）。
#   - 受け手が GRO で受けるとき（Linux のクライアント等）は受け手の CPU も下がる。
#
# 注意:
#   - Linux 5.0+ でサポート（他の OS では無視）
#   - 経路のデバイスが GSO で送れない（チェックサムのオフロードが無い・IPsec 等でカーネルが
#     EIO / EINVAL を返す）ときは、そのソケットの GSO を自動で切り、拒まれた束を 1 パケットずつ
#     送り直す（warn を 1 回出す）
#
# デフォルト: true
gso_gro_enabled = true

# Alt-Svc（HTTP/1.1・HTTP/2 応答での HTTP/3 広告）
# 関連キーはすべて [http3] に集約。[http3] enabled = true のときのみ有効。
alt_svc_enabled = true          # 既定: true。false で広告を抑制
# alt_svc = "h3=\":443\"; ma=86400"  # 任意の全文上書き（未指定時は listen ポートから自動生成）
# alt_svc_ma_secs = 86400            # 自動生成時の max-age（秒、既定 86400）
```

### 注意事項

- HTTP/3はUDPベースのため、**kTLSは使用不可**です（TCPを使用しないため）
- UDPポート443をファイアウォールで開放する必要があります
- Linux の io_uring バックエンドでは、UDP の受信経路を 2 つの環境変数で切り替えられます（設定キーではありません）。
  - `VEIL_H3_MULTISHOT=0`: パイプライン化した `IORING_OP_RECVMSG` の受信を無効にし、POLL + `recvmmsg`/`sendmmsg` へ落とします（Linux の `epoll` ビルドは常にこの経路です）。送信の `IORING_OP_SENDMSG` のパイプラインも止まり、このとき `VEIL_H3_BUFRING` は効きません。
  - `VEIL_H3_BUFRING=1`（**実験的**・既定は無効）: 登録済みの provided buffer ring（`IORING_REGISTER_PBUF_RING`）を使う `IORING_RECV_MULTISHOT` で受信します。試したカーネルが ring の登録を `EINVAL` で拒否したため、実機では検証できていません。登録・アームに失敗したときは自動でパイプライン受信へフォールバックします。
- `[http3] enabled = true` のとき、HTTP/1.1・HTTP/2 応答に `Alt-Svc` で HTTP/3 を広告します（設定はすべて `[http3]`：`alt_svc_enabled`、任意で `alt_svc` / `alt_svc_ma_secs`）

## WebSocketサポート

WebSocket（RFC 6455）のプロキシに対応しています。
`Connection: Upgrade` と `Upgrade: websocket` ヘッダーを自動検出し、
双方向のデータ転送を行います。

WebSocket は HTTP/1.1 の接続（平文・TLS）で受けます。有効にすれば HTTP/2（RFC 8441）・HTTP/3（RFC 9220）の拡張 CONNECT でも受けます。
拡張 CONNECT は既定で無効です。`[http2] enable_connect_protocol = true`・`[http3] enable_connect_protocol = true` で
`SETTINGS_ENABLE_CONNECT_PROTOCOL` を広告します。無効のときブラウザは WebSocket 用に HTTP/1.1 の別の接続を張り、
HTTP/3 だけを受けるリスナーでは WebSocket を使えません。

### HTTP/2・HTTP/3 の上の WebSocket（拡張 CONNECT）

```toml
[http2]
enable_connect_protocol = true   # SETTINGS_ENABLE_CONNECT_PROTOCOL を広告する（RFC 8441）

[http3]
enable_connect_protocol = true   # SETTINGS_ENABLE_CONNECT_PROTOCOL を広告する（RFC 9220）
```

- クライアントは 1 本のストリームで `CONNECT` と `:protocol = websocket`・`:scheme`・`:path`・`:authority` を送ります。
  要求は `:path` への `GET` と同じにルーティング・検査します（ホスト・パス・`[route.security]`・Proxy-Wasm の要求ヘッダ）。
- `Proxy` のルートでは上流へ HTTP/1.1 の WebSocket のアップグレードを送ります（常に HTTP/1.1。`Sec-WebSocket-Key` は veil が作り、
  `Sec-WebSocket-Accept` を確かめます）。上流の `101` はクライアントのストリームでは `200` になります。`Sec-WebSocket-Protocol`・
  `Sec-WebSocket-Extensions` は残し、ルートの応答ヘッダの方針を通します。上流がアップグレードしなければ、その状態・ヘッダ・本文を
  ストリームで返します。
- その後はストリームの DATA フレームが両方向の WebSocket のバイト列を運びます。フロー制御は消費に連動します（遅い上流はバッファを
  溜めずにクライアントを遅くします）。クライアントがストリームを終えると上流の接続を半分閉じ、上流が正しく閉じる（TCP の FIN、TLS では close_notify）とストリームを終えます。TLS の
  上流が close_notify を送らずに閉じるとリセットします。
  エラー・`websocket_idle_timeout_secs`・graceful shutdown はストリームをリセットします（HTTP/2 は `RST_STREAM(CANCEL)`、
  HTTP/3 は `H3_REQUEST_CANCELLED`）。切れたトンネルを正常な終わりに見せません。
- トンネルのストリームには `stream_idle_timeout_secs`・要求本文のタイムアウトを適用しません（そもそもアイドルになるため）。
  ルートの `websocket_idle_timeout_secs` を使ってください。トンネルは接続の `max_concurrent_streams` に数えます。
- `Proxy` のルートで `:protocol` が `websocket` 以外なら 501、`Proxy` 以外のルート（ライブラリのハンドラを除く）は 400 です。
- `:protocol` は `CONNECT` にだけ、かつ設定を広告しているときだけ受け付けます。それ以外はストリーム（HTTP/2）・要求（HTTP/3）を
  不正として拒否します。
- 素の `CONNECT` のトンネルは中継しません。ルートを選ぶ前に断ります。HTTP/1.1 は要求先の形（`CONNECT host:443`・
  `CONNECT /path`）によらず 400、HTTP/2 はストリームを `PROTOCOL_ERROR` でリセットします。HTTP/3 は 405 で、`:protocol` の無い
  `CONNECT` に `:scheme` か `:path` が在れば不正な要求として扱います。

### 動作

1. クライアントからの Upgrade リクエストを検出（`Proxy` のルートへの HTTP/1.1 の `GET`、または HTTP/2・HTTP/3 の拡張 `CONNECT`）
2. バックエンドに Upgrade リクエストを転送（常に HTTP/1.1）
3. 101 Switching Protocols を受信（それ以外の応答は全体を返して接続を閉じる）
4. 両方向にバイトを中継します。中継は両側を同時に待ち、データの届いた側からコピーします（ユーザー空間のバッファを通します。
   アイドルのトンネルは CPU を使いません）
5. どちらかの接続が閉じる・アイドルの上限（`websocket_idle_timeout_secs`）を過ぎる・graceful shutdown が始まるまで継続

`websocket_poll_*` は廃止済みで、無視します。詳細は「[WebSocket設定](routing.md#websocket設定)」を参照してください。

### 設定例

WebSocketは通常のProxyバックエンドで自動的にサポートされます:

```toml
[[route]]
[route.conditions]
host = "example.com"
path = "/ws/*"
[route.action]
type = "Proxy"
url = "http://localhost:3000"

# 10 分データが流れないトンネルを閉じる
[route.security]
websocket_idle_timeout_secs = 600
```

### 対応バックエンド

| プロトコル | サポート |
|-----------|---------|
| HTTP → WS | ✅ |
| HTTPS → WSS | ✅ |
