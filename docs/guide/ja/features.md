# 機能一覧

[← ドキュメント目次](README.md) · [English](../features.md)

## 特徴

### コア機能
- **非同期I/O**: 独自実装 io_uring ランタイムによる効率的なI/O処理（データプレーンで monoio/tokio に非依存）
- **TLS**: rustls によるメモリ安全な Pure Rust TLS実装
- **kTLS**: rustls + 独自実装のカーネル TLS モジュールによるカーネル TLS オフロード（Linux 5.15+ と FreeBSD。既定は無効。[プラットフォーム対応](platforms.md)と [TLS](tls.md) を参照）
- **HTTP/2**: TLS ALPN ネゴシエーションによる HTTP/2 サポート（ストリーム多重化、HPACK 圧縮）
- **H2Cサーバー**: TLSなしのHTTP/2 Cleartext (H2C) サーバーサポート（Prior Knowledgeモード、RFC 7540 Section 3.4）
- **HTTP/3**: QUIC/UDP ベースの HTTP/3 サポート（quiche。輻輳制御は `[http3]` で設定。Linux では GSO/GRO）。Linux io_uring バックエンドでは、受信は空のソケットで待つ `IORING_OP_RECVMSG` を 1 本だけにし、溜まったデータグラムは非ブロッキング（`MSG_DONTWAIT`）の RECVMSG 最大 `mmsg_batch_size` − 1 本で 1 回の `io_uring_enter` にまとめて掻き出します。送信は `IORING_OP_SENDMSG`（GSO 付き）を複数の SQE にまとめます。Linux の `epoll` ビルドと `VEIL_H3_MULTISHOT=0` のときは POLL + `recvmmsg`/`sendmmsg` を使います。[HTTP/3サポート](protocols.md#http3サポート) を参照してください。1-RTT 接続確立（0-RTT のデータは受け付けますが、要求の処理はハンドシェイクの完了後です）
- **高速アロケータ**: veil 専用の thread-per-core アロケータ **veil-alloc**（unix の `full`。ワーカーがアイドルになると空き領域を OS へ返す）、チューニングした mimalloc（既定 feature と Windows の `full-windows`）、システムアロケータ（macOS の `full-macos`）、チューニングした libc の jemalloc（FreeBSD）。[メモリアロケータ](performance.md#メモリアロケータ) を参照
- **高速ルーティング**: Radix Tree (matchit) によるO(log n)パスマッチング

### プロキシ機能
- **コネクションプール**: バックエンド接続の再利用によるレイテンシ削減（HTTP/1.1・HTTPS・**H2C/HTTP-2** バックエンド対応）。**上流 HTTP/2 は多重化します**: 複数の下流要求が上流の 1 本の接続を共有し、相手の `SETTINGS_MAX_CONCURRENT_STREAMS` を守り（満杯なら 2 本目の接続を張ります）、GOAWAY にも従います。要求本文は接続・ストリーム両方のフロー制御に従い、遅いクライアントは上流を止めるのでメモリは増えません。拒否された・GOAWAY されたストリームと、応答ヘッダの前に失敗した冪等な要求は 1 回だけ再送します。HTTP/1.1・HTTP/2・HTTP/3 のフロントエンドが `use_h2c` の上流に、ALPN 経由で HTTPS の上流にも使います: `http2 = "auto"`（既定）は HTTP/2・HTTP/3 のクライアントの要求に `h2, http/1.1` を提示し、バックエンドが選べば HTTP/2 を使います（HTTP/1.1 のクライアントは HTTP/1.1 のままです）。`"on"` は必須、`"off"` は HTTP/1.1 のままです（[ルーティング](routing.md) を参照）
- **ロードバランシング**: 複数バックエンドへのリクエスト分散（Round Robin/Least Connections/IP Hash/Weighted/Consistent Hash）
- **ヘルスチェック**: HTTP/TCP/gRPCによるアクティブヘルスチェックと自動フェイルオーバー（HTTP: ステータスコード検証、TCP: 接続確認のみ、gRPC: Health Checking Protocol）
- **L4ストリームプロキシ**: TCP/UDPのロードバランシング（RoundRobin/LeastConn）、TLSパススルー（TCPのみ）、`splice(2)` によるカーネル内ゼロコピー転送（TCP、ユーザースペースバッファなし）、UDPはセッションテーブル方式＋アイドルタイムアウト退去、接続数/セッション数制限（`l4-proxy` feature が必要）
- **サーキットブレーカー**: サーバー単位のサーキットブレーカー（Closed→Open→HalfOpen）、Outlier Detection/排除（`metrics` feature が必要。リクエストリトライは未実装）
- **プロキシキャッシュ**: HTTP/1.1・HTTP/2・HTTP/3 のクライアントで共有するメモリのレスポンスキャッシュ（ETag/304、stale-while-revalidate、stale-if-error）。ルートの `max_memory_size` がそのストアの上限で（同じ値のルートは 1 つのストアを分け合います。既定は 100 MB）、保存するときに守ります。ディスクのキャッシュはまだ使えません
- **キャッシュPurge管理API**: HTTPでキャッシュ無効化（`PURGE`メソッド または `POST /__admin/cache/purge`）、exact/prefix/glob/all モードとBearerトークン認証
- **バッファリング制御**: 低速クライアントによるバックエンド占有防止のためのレスポンスバッファリング（Streaming/Full/Adaptiveモード）
- **WebSocketサポート**: Upgradeヘッダー検知による双方向プロキシ。HTTP/2・HTTP/3（拡張 CONNECT）では `enable_connect_protocol = true`（既定 `false`）が必要で、上流の接続は常に HTTP/1.1 です
- **H2C (HTTP/2 over cleartext)**: TLSなしのHTTP/2バックエンド接続（gRPC対応）
- **ヘッダー操作**: リクエスト/レスポンスヘッダーの追加・削除（X-Real-IP, HSTS等）
- **リダイレクト**: 301/302/307/308 HTTPリダイレクト（パス保持オプション付き）
- **SNI設定**: HTTPSバックエンドへのIP直打ち時にSNI名を指定可能（仮想ホスト対応）
- **ルート単位のトラフィック制御**: 固定応答（`type = "Respond"`）、上流への重み付き分割（カナリア）、フォルト注入（中断）、CORS（プリフライトと実際の応答。`[route.traffic]`。[ルーティング](routing.md) 参照）
- **上流の mTLS**: 上流ごとのクライアント証明書・信頼アンカー・期待する SAN（SPIFFE ID 等。[TLS](tls.md) 参照）

### HTTP処理
- **Keep-Alive**: HTTP/1.1 Keep-Alive完全サポート
- **Chunked転送**: RFC 7230準拠のChunkedデコーダ（ステートマシンベース）
- **Viaヘッダー**: RFC 7230 Section 5.7.1準拠のViaヘッダー挿入（プロキシチェーン追跡）
- **100 Continue**: RFC 7231 Section 5.1.1準拠のExpect: 100-continue対応
- **Hostヘッダー検証**: RFC 9112 Section 3.2準拠のHTTP/1.1必須Hostヘッダーチェック（`Host` の無い要求は 400）。`Host` の無い HTTP/1.0 の要求は受け付け、空のホストで経路を選びます（`host` 条件のあるルートには当たらず、無いルートに当たります）。HTTP/1.0 の接続は、要求に `Connection: keep-alive` があるときだけ開いたままにします
- **HTTP/1.0 への応答**: HTTP/1.0 の要求へ中継する応答には `Transfer-Encoding` を付けません。長さの分からない応答は、`Connection: keep-alive` があっても、veil が接続を閉じることで終わりを示します。開いたままの接続の応答には `Connection: keep-alive` を付けます。`Expect: 100-continue` へは `100 Continue` を返さず、`Transfer-Encoding` の付いた要求は応答の後に接続を閉じ、上流の応答が `chunked` 以外の転送符号を使うときは 502 を返します
- **Hop-by-hopヘッダー**: RFC 7230 Section 6.1準拠のヘッダー削除（Connection, Keep-Alive, TE等）
- **Rangeリクエスト**: RFC 7233準拠のRangeヘッダー解析と206 Partial Contentサポート
- **TEヘッダー**: RFC 7230 Section 4.3準拠のTEヘッダー解析（trailersサポート）
- **バッファプール**: スレッドローカルバッファプール（サイズ設定可能、メモリアロケーションオーバーヘッド削減）
- **レスポンス圧縮**: Gzip/Brotli/Zstdによる動的圧縮（Accept-Encodingネゴシエーション対応）

### パフォーマンス
- **CPUアフィニティ**: ワーカースレッドは既定では CPU コアに固定しません。`[performance] cpu_affinity = "cores"` で固定できます（[CPU アフィニティ](performance.md#cpu-アフィニティ) を参照）
- **CBPF振り分け**: SO_REUSEPORT のグループに付けるカーネル内の classic BPF による、フローハッシュ（4 タプル）ベースのワーカー選択。同一接続を固定ワーカーへ振り分けます（Linux 4.6+。`reuseport_balancing = "cbpf"`、既定は `kernel`）。HTTP の TCP リスナーでは、接続の集約（既定で有効）が動いている間はそちらのプログラムに替わります（[SO_REUSEPORT CBPFロードバランシング](performance.md#so_reuseport-cbpfロードバランシング) を参照）
- **OpenFileCache**: ファイルメタデータのキャッシュ（open・metadata・MIME タイプ）で、静的ファイル配信のシステムコールを減らします。キャッシュミス時のブロッキングな探索とディスク読み込みは専用のオフロードスレッドプール（完了を eventfd + POLL_ADD で通知）で実行し、io_uring イベントループをブロックしません
- **静的ファイル本体キャッシュ**（既定オフ）: `[static_file_cache]` / `[route.static_file_cache]` は、`sendfile(2)` を使えない経路（HTTP/2・HTTP/3・ユーザー空間 TLS の HTTP/1.1）のためにファイルの本体をメモリに持ちます。ヒットしたときはシステムコールも確保もオフロードの往復もありません。kTLS の HTTP/1.1 と FreeBSD の平文 HTTP/1.1 は常に `sendfile(2)` を使います。[静的コンテンツキャッシュ](compression-cache.md#静的コンテンツキャッシュと圧縮結果のキャッシュ) を参照
- **静的配信の圧縮結果キャッシュ**（既定オフ、`[static_file_cache]` に追従）: File ルートの圧縮結果をパス・エンコーディング・圧縮レベル単位でキャッシュし、HTTP/2・HTTP/3 の静的配信が同じファイルを毎回圧縮し直さないようにします。専用のスイッチは無く、本体のエントリと一緒に捨てるので、古い圧縮結果を返すことはありません
- **HTTP/2 レスポンスストリーミング**: 圧縮しない応答は、バックエンドの本文が届くのに合わせて DATA フレームで HTTP/2 クライアントへ転送します（`Content-Length` も `Transfer-Encoding: chunked` も同じです）。各 DATA フレームは HTTP/2 のフロー制御に従うので、クライアントの受信速度に応じたバックプレッシャが効き、メモリは本文の大きさに比例して増えません
- **HTTP/2 送信フレーム連結（コアレッシング）**: 1 レスポンス分の全フレーム（HEADERS・DATA・gRPC トレーラ）を接続ごとの 1 つのバッファに追記して 1 回の書き込みで送ります。最小構成のレスポンスでも書き込みは 1 回で、HEADERS が最初の DATA より先にワイヤへ出ることもありません
- **HTTP/2 リクエストストリーミング（アップロード）**: 条件を満たすプロキシのアップロードは、要求の HEADERS が届いた時点でバックエンドへ接続し、本文を溜めずに DATA フレームを 1 つずつ転送します。遅いバックエンドはフロー制御でクライアントを絞ります（[要求と応答のストリーミング](protocols.md#要求と応答のストリーミング) を参照）
- **HTTP/2 ストリーム多重化**: 1 つの HTTP/2 接続の要求は並行に処理するので、遅いバックエンドの応答が 1 つあっても、同じ接続の他のストリームは止まりません。
- **io_uring の提出の束ね**: Linux の io_uring バックエンドでは、ワーカーの 1 周回で積んだ操作を、ワーカーが待ちに入る 1 回の `io_uring_enter` でまとめて提出します。
- **WASM gRPC 呼び出し**: `proxy_grpc_call` / `proxy_grpc_stream` / `proxy_grpc_send` は専用スレッドで、上流ごとの HTTP/2 接続プールを使って動き、メッセージは届くたびに配送します（[Wasm](wasm.md) を参照）。
- **HTTP/3 ストリーミング（双方向）**: 条件を満たすプロキシの要求は双方向にバックプレッシャ付きでストリーミングし、h2c の上流は全二重で中継します（クライアントストリーミングと双方向の gRPC が使えます）。溜める要求がワーカーの他の接続を止めることはありません（[ストリーミングと上流の接続](protocols.md#ストリーミングと上流の接続) を参照）

### 運用機能
- **Graceful Shutdown**: SIGINT/SIGTERMによる安全な終了
- **Graceful Reload**: SIGHUPによる設定のホットリロード（ゼロダウンタイム）
- **TLS証明書ホットリロード**: mtimeの変化検知＋ArcSwapによるゼロダウンタイム証明書ローテーション（既存接続は旧証明書を使い続け、新しいハンドシェイクのみ新証明書を自動適用）。**HTTP/1.1・HTTP/2 に加え HTTP/3（QUIC/quiche）も対応**します。HTTP/3 では、リロードのために持つ秘密鍵の PEM の写しを全ワーカーの適用後にゼロ化します
- **パニックリカバリー**: 接続レベルのパニックキャッチによるワーカースレッド復帰処理（影響は該当接続のみ）
- **非同期ログ**: ftlog による高性能非同期ログ
- **設定バリデーション**: 起動時の詳細な設定ファイル検証
- **Prometheusメトリクス**: メトリクスエンドポイントでリクエスト数、レイテンシ、アクティブ接続数、アップストリーム健康状態、サーキットブレーカー状態、コネクションプール統計、gRPC/WASM実行時間等を出力（要設定、デフォルト無効）。再起動なしでランタイム有効/無効切り替え対応
- **OpenTelemetry（OTLP/HTTP）**: Prometheusメトリクスを任意のOTLPコレクタ（Grafana Tempo, Jaeger等）へプッシュ配信。専用 std スレッドで完全tokio-free（`opentelemetry` feature が必要）

- **VDS（Veil Discovery Service）**: 制御プレーンが xDS 方式のロングポーリング・バージョン・ACK/NACK でルート・アップストリームと、ノードが許した実行時の値を配信。通常のホットリロード経路で適用（`vds` feature が必要で `full*` に含まれます。[VDS](vds.md) を参照）
- **ACME**: HTTP-01 による TLS 証明書の自動発行・更新（Let's Encrypt など）。初回起動は仮の自己署名証明書で、発行後は無停止でホットリロード（`acme` feature が必要で `full*` に含まれます。[ACME](acme.md) を参照）

### セキュリティ
- **HTTP to HTTPSリダイレクト**: HTTPアクセスを自動的にHTTPSへ301リダイレクト
- **同時接続数制限**: グローバルな接続数上限設定
- **レートリミッター**: スライディングウィンドウ方式のレート制限
- **IP制限**: CIDR対応のIPアドレスフィルタリング
- **クライアント証明書**: `[tls] client_auth`・`client_ca`、一覧の ID だけを受ける `client_allowed_sans`。HTTP/1.1・HTTP/2・HTTP/3 で効きます（[TLS](tls.md) を参照）。
- **JWT**: `[route.jwt]` でトークン（RS/PS/ES、`iss`・`aud`・`exp`）と claim の条件を検証し、通らなければ 401 / 403（`jwt` feature が必要で `full*` に含まれます。[セキュリティ](security.md) 参照）
- **権限降格**: root起動後の非特権ユーザーへの降格
- **seccompフィルタ**: BPFベースのシステムコール制限 + 引数の検査（mmap/mprotect の PROT_EXEC・socket のファミリ・ioctl・prctl・clone の名前空間）（オプション）
- **io_uringオペコード制限**: リング作成時に `IORING_REGISTER_RESTRICTIONS` を適用し、必要なオペコード（ACCEPT/RECV/SEND/SENDMSG/CONNECT/TIMEOUT/SPLICE/POLL_ADD）のみ許可
- **Landlockサンドボックス**: ファイルシステムアクセス制限（Linux 5.13+）
- **systemdサンドボックス**: 名前空間隔離・システムコール制限対応

### API サーバライブラリ

veil はライブラリとして組み込み、Rust・C・Python で API サーバを書けます（[API サーバライブラリ](library.md)を参照）。
これらの feature は `default` にも `full*` にも含まれないため、プロキシ本体のバイナリにライブラリのコードは入りません。

| feature | 説明 |
|---------|------|
| `handler` | ネイティブ `Handler` ルート、`Request`/`Response`、設定ビルダ、ライブラリ既定設定（`127.0.0.1:8080` で平文 HTTP/1.1 + h2c、ループバックのみ、TLS 不要） |
| `macro` | `#[veil::route]`・`#[veil::main]`・`#[veil::l4_handler]`・`#[derive(veil::Schema)]` |
| `openapi` | OpenAPI 3.1 の生成、`/openapi.json`、Swagger UI、FastAPI 形式の 422 検証 |
| `tokio-compat` | tokio 無しの tokio 互換レイヤー。tokio 前提のライブラリが veil のランタイムで動く（`api` に含む） |
| `tokio-compat-bridge` | `tokio-compat` の代わりに tokio ランタイムを同梱する版（`tokio-compat` と排他） |
| `l4-handler` | `[[l4]]` リスナーの TCP/UDP を Rust 関数で処理 |
| `grpc-handler` | gRPC サーバ（メッセージは利用者の codec が符号化。`veil-build` 経由なら prost） |
| `api-core` | `tokio-compat` / `tokio-compat-bridge` 以外の上記すべて |
| `api` | `api-core` + `tokio-compat` |

C（`crates/veil-capi`、`libveil.so`/`libveil.a`）と Python（`crates/veil-python`）のバインディングは、同じコードの上に作られた別クレートです。

### サービスメッシュのデータプレーン

veil はメッシュのプロキシ（Istio の Envoy、Linkerd の linkerd2-proxy）を置き換えられます（[サービスメッシュのデータプレーン](mesh.md)
を参照）。これらの feature は `default` にも `full*` にも含まれません（Linux のみ）。

| feature | 説明 |
|---------|------|
| `mesh` | メッシュのエンジン（透過転送・mTLS・HTTP/1.1 / HTTP/2 / L4・メッシュのモデル） |
| `mesh-istio` | `mesh` + Envoy 互換（ブートストラップ・Delta ADS / SDS・Envoy の管理 API）。`envoy` として起動 |
| `mesh-linkerd` | `mesh` + linkerd2-proxy 互換（identity・destination・policy・tap）。`linkerd2-proxy` として起動 |

Istio の WasmPlugin には `wasm`、コンテナでは `epoll` を足します（コンテナの既定の seccomp は io_uring を拒否します）。
