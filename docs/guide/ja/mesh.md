# サービスメッシュのデータプレーン（Envoy・linkerd2-proxy の代わりに veil）

[← ドキュメント一覧](README.md) · [English](../mesh.md)

veil は**メッシュのプロキシそのもの**を置き換えられます。Istio が注入する Envoy（サイドカー・ingress / egress
ゲートウェイ・ambient の waypoint）と、Linkerd が注入する linkerd2-proxy。制御プレーン（istiod、Linkerd の
destination・identity・policy）は無改造のまま使い、veil の Pod と本家のプロキシの Pod が同じメッシュで相互に
通信します。メッシュのプロキシを残して[その横で veil を動かす構成](kubernetes.md)とは別のものです。

```
                 istiod / Linkerd の制御プレーン（無改造）
                    │ xDS（ADS・SDS）          │ Destination / Policy / Identity の gRPC
   ┌────────────────▼───────┐        ┌────────▼───────────────┐
   │ pilot-agent + veil     │◀──────▶│ linkerd2-proxy-identity │
   │ （/usr/local/bin/envoy） │ mTLS │ + veil（linkerd2-proxy）  │
   └────────────────────────┘        └─────────────────────────┘
```

## 仕組み

- **別のエンジン。** メッシュのデータプレーンは独立したモジュールです（feature は `mesh`・`mesh-istio`・
  `mesh-linkerd`）。既存のプロキシの経路は変えていません。メッシュの feature を付けないビルドにメッシュのコードは入らず、
  `default`・`full*` にも入りません。
- **起動のされ方で切り替わる同じバイナリ。** `argv[0]` が `envoy`（Istio の pilot-agent は `/usr/local/bin/envoy` を
  起動する）なら Envoy のブートストラップを読み、pilot-agent の UDS で Delta ADS・SDS を話します。`argv[0]` が
  `linkerd2-proxy` なら環境変数 `LINKERD2_PROXY_*` を読み、Linkerd の制御プレーンと gRPC で話します。
- **1 つのモデル。** Envoy の xDS も Linkerd のポリシーも同じ中間表現（リスナー・フィルタチェーン・ルート・クラスタ・
  エンドポイント・RBAC）に変換します。更新は無停止で差し替わり、データプレーンは読むだけです。長く使われる接続の要求も
  次の要求から新しい設定を使います。更新で受け口や HTTP の設定が無くなった時と、TLS の条件が変わってその接続を受け入れられなく
  なった時（クライアント証明書が必須になった等）は、接続を終えます（HTTP/1.1 は次の要求の前に閉じ、HTTP/2 は GOAWAY を送り、
  処理中のストリームを終わらせてから閉じます）。TCP の接続（L4 の中継）と、確立した WebSocket は、受けた時の設定のまま続きます。
- **透過転送**はメッシュ自身の iptables（istio-init / istio-cni・linkerd-init）と `SO_ORIGINAL_DST` を使います。Linux のみです。

## イメージ

どちらも veil は静的リンクの **musl** 版で、それ以外は本家のプロキシのイメージのままです（pilot-agent とテンプレート、
linkerd2-proxy-init と linkerd2-proxy-identity）。

```bash
docker build -f docker/Dockerfile.musl --build-arg CARGO_FEATURES=mesh-istio,mesh-linkerd,epoll,wasm -t veil:musl-mesh .
docker build -f docker/Dockerfile.mesh-istio   -t veil.local/istio-proxy:1.31.1 .        # /usr/local/bin/envoy を差し替え
docker build -f docker/Dockerfile.mesh-linkerd -t veil.local/linkerd-proxy:edge-26.10.1 . # /usr/lib/linkerd/linkerd2-proxy を差し替え
```

`epoll` は readiness reactor を選びます（コンテナの既定の seccomp は io_uring を拒否します）。`wasm` は Istio の WasmPlugin に
要ります。`epoll` を付けないビルドは io_uring を使います。Istio のサイドカーでは動きます（注入される `istio-proxy` のコンテナには seccomp の
指定がありません）が、Linkerd では動きません（注入がプロキシに `seccompProfile: RuntimeDefault` を
付けるため、veil はその旨を出して起動時に終わります）。試験した版は Istio 1.31.1 と Linkerd edge-26.10.1（proxy v2.370.0）です。

## Istio

| 対象 | 方法 |
|------|------|
| サイドカー | Pod の注釈 `sidecar.istio.io/proxyImage: veil.local/istio-proxy:1.31.1`（名前に `/` が無いと注入のテンプレートが無視する）。メッシュ全体なら `istioctl install --set values.global.proxy.image=...` |
| ingress / egress ゲートウェイ（Istio の Gateway） | ゲートウェイの Deployment に `inject.istio.io/templates: gateway` と同じ注釈 |
| Gateway API のゲートウェイ・ambient の waypoint | `spec.infrastructure.parametersRef` で ConfigMap を指し、その `deployment` のオーバーレイで `istio-proxy` コンテナのイメージを指定する |

対応しているもの（同じメッシュの中で、本家のプロキシ・veil・両者の混在で確認）:

- サイドカーの inbound / outbound（virtualInbound / virtualOutbound・元の宛先・プロトコルの検出）、HTTP/1.1・
  HTTP/2（h2c・gRPC）・TCP・パススルー、`PERMISSIVE` / `STRICT` の mTLS（Istio の ALPN・SAN の検証・XFCC・
  `127.0.0.6` からの inbound）、peer metadata の交換（Istio の観測のラベル）。
- トラフィック管理のタスク: フォルト注入（abort・delay）、タイムアウト、リトライ、ヘッダの変更、トラフィックの移行、
  書き換えとサブセット、ミラーリング、サーキットブレーカと外れ値検出、一貫性ハッシュ。
  - CORS（`corsPolicy`）: 許す origin の preflight には veil が答え、応答に CORS のヘッダを付けます。`exact: "*"` の項目は
    すべての origin を許します（`allowCredentials: true` でも要求の `Origin` をそのまま返すので、どのサイトからも資格情報
    つきの要求ができるようになります）。veil がヘッダを付ける時は、上流の `Access-Control-Allow-Origin` と
    `-Allow-Credentials`（`exposeHeaders` があれば `-Expose-Headers` も）を置き換えます。origin を 1 つでも許すルートの
    応答には `Vary: Origin` が付きます。ほかの origin の preflight は上流へ渡します。`unmatchedPreflights: IGNORE` なら
    `403` で答えます。許していない origin への応答では、アプリの付けた CORS のヘッダはそのまま残ります（`corsPolicy` は、
    アプリの許可を絞りません）。要求の一部にだけ効かせる指定（`filter_enabled` が 100% 未満。0% を含む）は適用せず、CORS の
    ヘッダを足しません。ルートか仮想ホストの `typed_per_filter_config` が CORS を切る指定（`FilterConfig` の
    `disabled: true`）や veil の読めない値なら、CORS のヘッダを付けず、仮想ホストの指定も引き継ぎません。
  - WebSocket: ルートの `upgrade_configs` の `websocket` の指定は、`HttpConnectionManager` の指定をどちらの向きにも
    上書きします。アップグレードを通さない要求は、`Upgrade` を付けない普通の要求として上流へ渡します。それでも上流が `101` を
    返した場合は、`502` を返して接続を閉じます。`upgrade_configs` に食い違う `websocket` の指定が 2 つあれば、WebSocket は
    無効になります。
  - トラフィックを分ける宛先の `headers.request.set` の `Host`・`:authority` は、その宛先へ送る Host を書き換えます。
    ルートの `rewrite.authority` も在れば、ルートの指定が勝ちます。
  - 外れ値検出の外し方と戻し方は Envoy と同じです。外す時間は `baseEjectionTime` × 続けて外した回数で、Envoy の
    `max_ejection_time`（既定は 300 秒と `baseEjectionTime` の大きいほう）まで延び、回数は外さない `interval` ごとに 1
    減ります。`max_ejection_time` が `base_ejection_time` より短いクラスタは拒否（NACK）し、直った版が届くまで、そこへの要求は
    503 になります。`maxEjectionPercent` は外れて
    いるエンドポイントの割合の上限で、これから外すものも数えます。Istio の既定の 10 % では、エンドポイントが 10 未満の
    サービスは 1 つも外しません。小さいサービスで外すには、DestinationRule の `maxEjectionPercent` を上げてください
    （2 つのエンドポイントの 1 つなら 50 など）。
  - ルートの `timeout` は、要求を上流へ全部送り終えた時点から数えます。クライアントが本文を送る時間は含みません。切れると
    クライアントへ 504 を返し、外れ値検出ではそのエンドポイントの失敗に数えます。再試行をまたいで 1 つなので、前の試行から
    引き継いだ `timeout` が切れたときは、その試行のエンドポイントの失敗に数えません。本文を送っている間は、クライアントが
    送るのをやめればアイドルの上限（HTTP/1.1 は 300 秒、HTTP/2 は `[http2] stream_idle_timeout_secs`）で終えます。期限の
    あるルートでは、上流が 300〜600 秒のあいだ本文をまったく受け取らなければ 504 で終えます（エンドポイントの失敗には数えません）。
- セキュリティ: `AuthorizationPolicy`（HTTP・TCP）、`RequestAuthentication`（インラインの JWKS の JWT）。
  - パスは、ルート・RBAC・JWT の照合の前に 1 回だけ正規化し、正規化したパスを上流へ送ります（HCM の `normalize_path`・
    `merge_slashes`・`path_with_escaped_slashes_action`。既定は Istio の `BASE` と同じで、HCM が `normalize_path` を
    書かないときも正規化します）。エスケープされたスラッシュの扱いで拒否する要求は 400（`DPE`）です。
    `#`（フラグメント）を含む要求先・UTF-8 でないバイトを含む要求先は 400 です（HTTP/2 はストリームのエラー。Envoy の
    フラグメントの拒否と同じです）。
  - 名前に下線（`_`）を含む要求のヘッダは、認可・JWT の検証・Wasm のフィルタ・ルートの照合の前に、HCM の
    `headers_with_underscores_action` のとおりに扱います。`REJECT_REQUEST` は 400（`DPE`。gRPC の要求には `grpc-status: 3`）で断り、
    `DROP_HEADER` はそのヘッダを除きます。設定が無ければ、そのまま渡します。HTTP/1.1 の chunked の要求のトレーラも同じです。
    `REJECT_REQUEST` では、上流への要求を途中で打ち切り、400 を返して接続を閉じます。HTTP/2 の要求のトレーラは、上流へ渡しません。
    veil の知らない値なら、そのフィルタチェーンを閉じます（更新なら前の版を残します。どちらも NACK）。Istio は Gateway API の
    ゲートウェイに `REJECT_REQUEST` を付けるので、そこへそのような名前のヘッダを送るクライアントは 400 になります。
  - HTTP/1.1 の chunked の本文は厳格に読みます（RFC 9112 §7.1）。フレーミングの不正な要求は 400（`DPE`）で接続を閉じ、
    フレーミングの不正な応答は途中で切って両方の接続を閉じます。
  - JWT の検証を飛ばすのは CORS のプリフライト（`Origin` と `Access-Control-Request-Method` の両方がある `OPTIONS`）だけです。
    ほかの `OPTIONS` は普通の要求と同じに検証します。
  - JWT の `exp`・`nbf` があって負でない数でなければトークンを拒否します（小数の NumericDate は受けます）。
  - `outputPayloadToHeader`・`outputClaimToHeaders` のヘッダの名前は、検証した値だけに使います。`RequestAuthentication` の
    あるワークロードへの要求では、この名前のヘッダを、認可・ルートの照合・JWT の検証の後ろのフィルタより前に必ず消します
    （トークンの有無、パスが規則に当たるか、CORS のプリフライトかによりません）。付けるのは、そのプロキシが自分で検証した
    トークンの値だけです。
    - 大文字小文字や区切りの字だけが違う名前（`x-user` に対する `x_user`・`x.user`）も消します。多くのアプリケーションサーバが
      同じ変数として読むためです。
    - 手前のプロキシ（トークンを検証済みの Ingress Gateway など）が付けた値も消します。サイドカーには偽の値と見分けが
      付きません。Gateway の後ろでこのヘッダを使うには、トークンを渡し（Gateway の `RequestAuthentication` に
      `forwardOriginalToken: true`）、ワークロードにも同じ出力ヘッダを設定して、サイドカーに検証させてください。
    - payload のヘッダは、トークンの payload の部分をそのまま渡します（base64url。`=` で詰めるのは Envoy の
      `pad_forward_payload_header` を設定したときだけ）。claim のヘッダは、文字列・数・真偽値の claim に付けます。`.` を含む
      名前（`a.b.c`）は、まず入れ子の claim として、無ければその名前そのものの最上位の claim として読みます。
    - claim が無い・配列・オブジェクト・null・改行などの制御文字を含む・前後に空白かタブがあるときは、claim のヘッダは付きません。
    - 1 つの要求で複数のプロバイダがトークンを検証できたとき、2 つ以上が出すヘッダの値は、最初に成功したプロバイダのものです。
      認可が同じメタデータのキーで見る claim も同じです。そのトークンに claim が無ければ、ヘッダは付きません。
    - 次の設定は拒否（NACK）します: 出力先が `host`・`content-length`・接続に関わるヘッダ（`transfer-encoding` など）・veil が
      上流へ送るときに書き換えるヘッダ（`expect`・`x-forwarded-for`・`x-forwarded-client-cert`・`x-envoy-attempt-count`・
      `x-envoy-peer-metadata`・`x-envoy-peer-metadata-id`・`b3`・`x-b3-traceid`・`x-b3-spanid`・`x-b3-parentspanid`・
      `x-b3-sampled`）のもの、Envoy の `extract_only_without_validation` を使うもの。JWT のフィルタを持つフィルタチェーンは、
      動いている Pod でも新しい Pod でも閉じます（前の版は残りません）。設定を直すまで、一致する接続は閉じます。受信側の
      チェーンが閉じた新しいサイドカーは、準備ができません。
  - `remoteIpBlocks` は Envoy の「元のクライアントのアドレス」を使います: `use_remote_address` なら接続の相手、そうでなければ
    X-Forwarded-For の右から `xff_num_trusted_hops` 番目です。クライアントが書ける左端は使いません。
    その項目が IP アドレスとして読めなければ（`1.2.3.4`・`1.2.3.4:5678`・`::1`・`[::1]`・`[::1]:5678` を読みます）、
    `remoteIpBlocks` に判定が依る要求は 403 です。
  - 接続の相手のアドレスを使うゲートウェイ（`use_remote_address`）が上流へ送る `X-Forwarded-For` は 1 行です（設定した
    ヘッダの操作で足さない限り）。2 行以上で届いた時は、届いた順に 1 行へまとめてから、相手のアドレスを足します。
  - 手前に信頼するプロキシの無いゲートウェイ（`use_remote_address` で `numTrustedProxies` が 0。
    Istio の既定）は、クライアントの書いた転送系のヘッダを信頼しません。フィルタの前に、
    `x-forwarded-proto` を実際の接続の方式で置き換え、
    `x-real-ip`・`Forwarded`・`x-envoy-external-address`・`x-envoy-internal` を捨てます。
    `numTrustedProxies` が 1 以上なら、この名前のヘッダは受けたまま渡します。
  - veil が上流へ送るときに消す・付ける要求ヘッダは、大文字小文字や区切りの字だけが違う名前
    （`x-forwarded-client-cert` に対する `x_forwarded_client_cert`・`x.forwarded.client.cert`）も消し、その値は使いません。
    多くのアプリケーションサーバが同じ変数として読むためです。対象は `x-forwarded-client-cert`・`x-forwarded-for`・
    `x-envoy-peer-metadata`・`x-envoy-peer-metadata-id`・`x-envoy-attempt-count`・`l5d-client-id` と `l5d-orig-proto`
    （Linkerd）です。転送系の `x-forwarded-proto`・`x-real-ip`・`x-envoy-external-address`・`x-envoy-internal` の別名は、
    本来の名前のヘッダを渡す構成でも、どの受け口でも（Linkerd でも）消します。JWT の出力先に、この別名
    （`x_real_ip` など）は指定できません（拒否します）。
  - 評価できない値（UTF-8 でないヘッダと正規表現、読めない `X-Forwarded-For` の項目）は、一致とも不一致とも決めません。
    認可では、ほかの条件だけで結果が決まる要求は、そのとおりに扱います。結果がその値に依って変わる要求だけを 403 で
    断り、規則を書いた順やポリシーの名前には依りません。ルートは上から順に見て、一致するかを決められないルートに
    当たった時点で 400 を返します（後ろのルートは見ません）。どちらの応答も、フラグは `IH` です。
  - veil が評価できない RBAC の規則（CEL の条件、permission の `metadata`・`matcher`）は安全側に倒します: ALLOW のポリシーでは
    一致させず、DENY のポリシーでは常に一致させます（`not_rule`・`not_id` の下では反転）。そのようなポリシーを受け取ると
    ポリシー名付きで警告を出します。
  - JWT の claim でのルート（VirtualService の `headers`・`withoutHeaders` の `@request.auth.claims`）は、
    `RequestAuthentication` が検証したトークンの claim を見ます。
    検証済みのトークンが無ければ claim は無いものとして扱い、`headers` の条件は一致せず、
    `withoutHeaders` の条件は一致します。ブラウザのプリフライトはトークンを持たないので、
    claim の条件の無いルートを用意してください。
- 観測: Istio の標準メトリクス（pilot-agent の統合メトリクス経由の `istio_requests_total` 等。ワーカーごとにラベルの組は
  2,048 までで、それを超えた新しい相手はワークロード・プリンシパルを `unknown` にして数える）、Telemetry API の
  アクセスログ（Envoy の既定の書式）、分散トレース（Zipkin・B3）。
- WasmPlugin（ECDS → veil の Proxy-Wasm。Rust・Go の SDK で組んだモジュールが動きます。
  C++ SDK で組むモジュールは、WebAssembly の例外を使わずに組む必要があります。[C++ SDK](wasm.md#c-sdk) 参照）。リソースの `failStrategy`（既定の `FAIL_CLOSE` か
  `FAIL_OPEN`。Envoy の `failure_policy` では `FAIL_CLOSED`・`FAIL_OPEN`・`FAIL_RELOAD`）は veil の `failure_policy` になります
  （[Proxy-Wasm の失敗の扱い](wasm.md#失敗の扱い)）。失敗したフィルタは 503 を返すか、飛ばされます。`FAIL_OPEN` では読み込めない
  モジュールも設定を拒否せずに飛ばします。
  メッシュのデータプレーンがフィルタを呼ぶ段は、要求ヘッダと応答ヘッダだけで、段ごとに新しい context を作ります。Envoy と同じく、
  フィルタの要求の段の後にデータプレーンが作った応答（認可の拒否・ルートが無い・上流が無い・時間切れ）とフィルタのローカル応答でも
  応答ヘッダの段を呼び、そこでは `response.code_details` で応答の出どころを読めます
  （[Proxy-Wasm のプロパティの値](wasm.md#プロパティの値)）。データプレーンが作った応答とフィルタのローカル応答は、その段で
  `content-length` と `content-type` も持ちます。gRPC の要求へデータプレーンが作った応答は、代わりに `content-type`・
  `grpc-status`・`grpc-message` を持ちます（gRPC の要求へのフィルタ自身のローカル応答には `grpc-status` が付きません）。フィルタは
  `content-type` と gRPC の値を置き換え・削除できます。メッシュが自分で作った応答の `content-length` は、送る本文からメッシュが
  決めます。フィルタが消した・替えた・足した値はその 1 つの値に置き換わり、chunked では送りません。`HEAD` への応答は `GET` への
  応答と同じヘッダで本文を送らず、204 の応答は `content-length` も本文も持たず、304 の応答は本文を持ちません。上流から中継する
  応答も同じで、`HEAD` への応答・204・304 はヘッダで終わり（上流が本文を送っても渡しません）、フィルタが `:method` を書き換えても
  クライアント自身のメソッドで決めます。そうした応答はヘッダを書いたところで終え、上流のストリームの残りを待ちません（HTTP/2 の
  上流のストリームは、まだ開いていればリセットします）。流し続ける上流があっても、クライアントのキープアライブの接続は止まり
  ません。HTTP/2 の上流から HTTP/1.1 のクライアントへ中継する `HEAD` への応答と 304 の `content-length` は、どの値も同じ数として
  読めるときだけ残し、そうでなければ捨てます。フィルタのローカル応答には、フィルタが渡す枠付けと接続のヘッダ（`content-length`・
  `transfer-encoding`・`keep-alive`・`proxy-connection`・`upgrade`・`te`・`trailer`・`connection`）は載りません。フィルタの
  `connection` の値に token の `close` があれば、HTTP/1.1 の応答は `Connection: close` を持ち、メッシュは応答の後に接続を閉じます
  （HTTP/2 では見ません）。フィルタのヘッダの値の前後の空白とタブは除き、タブ以外の制御文字のある値のヘッダは捨てます。メッシュが
  作った応答とフィルタのローカル応答で、アクセスログと要求のメトリクスが記録する送ったバイト数は、書いた本文のバイト数です
  （`HEAD` への応答・204・304・書けなかった応答は 0）。応答は `1xx` になりません: 200〜599 の外のステータスのフィルタのローカル応答は 500 で送り、
  そのステータスの xDS の `direct_response` とフォルトの注入の abort は拒否（NACK）して、在る所を閉じ（前の版は残りません。
  そのルートは 500、仮想ホストに付けた abort はその仮想ホストの全部のルートが 500、リスナの HTTP の fault フィルタの abort は
  そのフィルタチェーンを閉じます）、Linkerd の
  FailureInjector の 200 未満のステータスは 500 で送ります。フィルタのローカル応答は自分の
  `content-type` をそのまま使い、本文があって `content-type` が無いときだけ `text/plain` になります。
  上流からの応答と同じく、フィルタが置いた `server` はデータプレーン自身のものに置き換わり、フィルタが置いた `date` はそのまま
  送ります。外れ値検出は、フィルタが応答を替えても上流の結果で数えます。`proxy_on_log`・要求と応答の本文の段・トレーラの段は呼ばないので、
  アクセスログやメトリクスを `proxy_on_log` で書くフィルタや、本文を読むフィルタはまだ動きません。
- ゲートウェイ: HTTP、`credentialName` の HTTPS `SIMPLE` / `MUTUAL`、TLS の `PASSTHROUGH`（SNI）、egress ゲートウェイ、
  Gateway API の `HTTPRoute`。
  `httpsRedirect: true` は、平文の要求に、ルートを選ぶ前に、
  同じ URL の `https://` への 301 を返します（使えるホストの無い要求は 400）。
  要求のホストの `:80` は落とし、`:80` 以外のポートは `Location` にそのまま残ります。
  TLS で届いたかは veil が受けた接続で決め、
  `x-forwarded-proto` を見るのは `numTrustedProxies` が 1 以上の時だけです。
  手前のロードバランサが TLS を終端する構成では、`numTrustedProxies` を設定し、
  かつロードバランサに `x-forwarded-proto: https` を付けさせてください（どちらかが欠けると回し続けます）。
  ヘッダを付けられない（TLS を終端するだけの L4 のロードバランサ）なら、そこで TLS を終端しないか、
  `httpsRedirect` を外してください。
- ambient: veil を **waypoint** にします（HBONE: 15008 の mTLS の上の HTTP/2 CONNECT、Envoy の内部リスナー、
  `filter_chain_matcher`）。waypoint での L7 の `AuthorizationPolicy` と `HTTPRoute` の振り分けを行います。ztunnel は本家のままです。
  受けるのは正しい形の HTTP/2 の `CONNECT`（`:method` と `:authority` だけ）で、`:scheme` か `:path` の在る `CONNECT` と、HTTP/1.1 の
  `CONNECT` は、認可とルートの前に断ります。
- `istioctl proxy-status` / `proxy-config`（listeners・routes・clusters・endpoints・secrets）。Envoy の管理 API（15000:
  `/config_dump`・`/clusters?format=json`・`/stats`・`/ready`・`/drain_listeners`・`/quitquitquit`）を返します。
- 準備の判定（`/ready` と、pilot-agent の準備確認が読む `/stats` の `server.state`）: Envoy と同じく、最初のリスナーと
  クラスタが届き、それらが参照する SDS の秘密（サイドカーの `default`・`ROOTCA`、ゲートウェイの `credentialName`）が全部
  届くか、参照の `initial_fetch_timeout`（無ければ 15 秒。`0s` は上限なし）が過ぎるまで準備ができません。istiod は
  `default`・`ROOTCA` を `0s` で送るので、サイドカーはそれらがどれだけ遅れても待ちます。`credentialName` には上限を付けない
  ので、Kubernetes の秘密が無いゲートウェイは 15 秒で準備ができ、届かなかった秘密の名前を警告に書きます。一度準備ができたら
  戻りません（後で秘密に問題が起きても準備できていないに戻らない）。SDS の秘密を参照しない構成は、リスナーとクラスタが届いた
  時点で準備ができます。
  当てる必要のある受け口を当てていない間も、準備はできません。サイドカーは、ポートを開く受け口（または内部の受け口）が拒否されて
  前の版が無い、受け口を復号できない、受信側の受け口のフィルタチェーンを閉じた、のどれかの時に待ちます。waypoint は、同じ拒否で
  待ち、閉じたフィルタチェーンでは、ポートを開く受け口のチェーンが全部閉じた時だけ待ちます。ゲートウェイは複数の人の設定が載るので、
  そのような受け口が残っていて、かつ、ポートを開く受け口に開いたフィルタチェーンが 1 つも無い間だけ待ちます。当てられない受け口は
  閉じたままで、理由は出し続けます。ポートを開かない受け口の拒否・閉じたルート・閉じた認可の規則は、準備を遅らせません。待つ間、
  `/stats` の `listener_manager.lds.update_success` は 0 のままです。一度準備ができたら戻りません。

## Linkerd

| 対象 | 方法 |
|------|------|
| サイドカー | Pod の注釈 `config.linkerd.io/proxy-image: veil.local/linkerd-proxy` と `config.linkerd.io/proxy-version: edge-26.10.1`、または `linkerd inject --proxy-image veil.local/linkerd-proxy --proxy-version edge-26.10.1` |

init コンテナ（`linkerd-init`）も同じイメージで動くので、veil のイメージには本家と同じ版のタグを付けます。

対応しているもの（同じメッシュの中で、本家のプロキシ・veil・両者の混在で確認）:

- identity: `linkerd2-proxy-identity` の CSR で `Identity.Certify`、証明書の有効期間の 70% で更新。証明書が届くと
  `/ready` が 200 になります。
- 宛先とポリシー: `OutboundPolicies.Watch`（プロトコルの検出、`HTTPRoute` / `GRPCRoute` の一致、ヘッダのフィルタ、
  リダイレクト、失敗の注入、重み付きのバックエンド、タイムアウト、リトライ、failure accrual）、`Destination.Get`
  （エンドポイント・ID・HTTP/2 のヒント・opaque transport）、`InboundServerPolicies.WatchPort`（`Server`・
  `AuthorizationPolicy`・`MeshTLSAuthentication`・ルート単位の認可・inbound の既定のポリシー）。
  - 拒否と無効なルート: `trafficPolicy: Deny` の `EgressNetwork` は、HTTP の要求に 403、gRPC の要求に `PERMISSION_DENIED` を返し、TCP と TLS の接続を閉じます。無効な `backendRef`（Service が無いなど）は、その重みの割合が失敗します（HTTP は 500、gRPC は `UNKNOWN`、TCP と TLS は接続を閉じます）。ほかのバックエンドへは振り直しません。veil が読めないフィルタの付いたルートとバックエンドも同じです（Linkerd が対応しない、`GRPCRoute` の `ResponseHeaderModifier` を含みます）。
  - ポリシーの制御プレーンに届かない時: この Pod がまだ使っていない宛先への接続を、平文で先へ送ることはありません。veil は、その宛先への最初の接続から数えて 3 秒まで、宛先についての最初の問い合わせの答えを待ちます。過ぎた後と、制御プレーンに届かない・応答を読めないと分かった後は、ポリシーが届くまで、新しい接続を待たずに閉じます。閉じた接続の再試行はアプリの側で行います。既に使っている宛先は、最後のポリシーで動きます。メッシュの外・クラスタの外の宛先も同じです。ポリシーなしで元の宛先へ送るのは、制御プレーンが「無い」と答えた時だけです。そのため、制御プレーンが止まっている間は、新しい宛先への接続は失敗します。`linkerd-destination` を 2 台以上にし、停止中も新しい宛先へ届く必要のある通信は `config.linkerd.io/skip-outbound-ports` で外してください。
  - ポリシーの変更の限界: 既に繋がっている TCP・TLS・WebSocket の接続は、`Deny` に替えても続きます。更新でポリシーの種類が HTTP から TLS か TCP に変わる時（`HTTPRoute` を消して `TLSRoute` だけが残るなど）、既に繋がっている HTTP の接続は、次の要求の時に終えます（HTTP/1.1 はその前に閉じ、HTTP/2 は GOAWAY を送り、処理中のストリームを終わらせてから閉じます）。
  - `TLSRoute`: 接続の SNI でルートを選びます。完全一致がワイルドカードより先、長いワイルドカードが短い物より先です。`*.example.com` は `a.example.com` と `a.b.example.com` に一致し、`example.com` には一致しません。どのルートにも一致しない接続は閉じます（`EgressNetwork` では `trafficPolicy` に従います）。`TLSRoute` の効く宛先では、TLS でない接続と SNI の無い TLS の接続は、ルートに `hostnames` が無くても閉じます。
  - ホスト名: `hostnames` の在る `HTTPRoute`・`GRPCRoute` は、そのホストへの要求にだけ効きます（送る側と受ける側の両方）。port・大文字と小文字・末尾の . 1 つは区別しません。完全一致がワイルドカードより先、長いワイルドカードが短い物より先、`hostnames` の無いルートが最後です。ルートの規則が 1 つも合わなければ、次のルートを見ます。どのルートにも合わない要求には 404 を返します（`EgressNetwork` では `trafficPolicy` に従います）。`hostnames` の在るルートが有る宛先では、`Host` の形が正しくない要求と、`Host` が `:authority` と違う要求にも 404 を返します。
  - `GRPCRoute`: `matches` の在る規則は、`POST` の要求にだけ効きます。`matches` の無い規則は、どの要求にも効きます。
  - 変換できないポリシー: ポリシーのホスト名・パス・プロトコルを veil が読めない時（パスの対応しない正規表現など）は、読めるポリシーが届くまで、そのポート・宛先への接続を断ります。前のポリシーで動いていた時も同じです（kubelet のプローブも断り、既に繋がっている HTTP の接続も終えます）。メソッド・ヘッダ・クエリの条件、フィルタ、リダイレクトだけが読めない時は、その規則に当たりうる要求に 500（gRPC は `UNKNOWN`）を返し、ほかの規則は動きます。読めない条件の規則は、もっと弱い規則を隠します。同じホスト名の規則に限らず、その要求に当たるはずだった別のホスト名のルート（`hostnames` の指定の無いルートなど）の規則も含むため、それらの要求も 500 になります。ID かポートを読めない端点は使いません。ポリシーが届いた後に、制御プレーンの応答そのものを解けない時は、前のポリシーのまま動きます。
  - 読めない認可: veil が読めない認可（知らない認証の種類・使える網が無い・除外や桁が読めない）は、どの相手にも一致しません。プロトコルの種類が読めない inbound のポートは、接続を断ります。警告に、ポート・認可の名前・欄を出します。
  - Linkerd の制御プレーンより先に、veil を新しくしてください。ポリシーに、その版の veil が知らない欄が在ると、veil は推測で動きません。その欄の在る認可はどの相手にも一致せず、その欄の在る条件・フィルタの規則は 500 で答え、ID にその欄の在るエンドポイントは使いません。その欄がパスかホスト名の条件に在る時、veil はその宛先・ポートのポリシーを読めません。前のポリシーを使っていた場合も、読めるポリシーが届くまで接続を断ります。SNI の条件に在る時は、その宛先への TLS の接続を断ります。欄の名前はログに出ます。
  - ヘッダの操作とリダイレクト: ヘッダの操作は、規則の段と `backendRefs` の段（`HTTPRoute`・`GRPCRoute`）の両方で効き、順は add、set、remove です（`remove` に書いた名前は、add や set にも書いていても消えます）。`backendRef` のリダイレクトと、veil が書けないヘッダの値（`Host` の付け足しなど）は、そのバックエンドの重みの分が 500 になります。規則の段のそのような値は、その規則が 500 になります。状態を省いたリダイレクトは 301 で答えます。300〜399 の外の状態や 65535 を超えるポートのリダイレクトは、その規則が 500 になります。
  - `Server` の `proxyProtocol` が `HTTP/1`・`HTTP/2`・`gRPC` のポートは、HTTP だけを受けます。ほかのプロトコル（アプリ自身が終端する TLS も）は断ります。そのようなポートには `opaque`・`TLS`・`unknown` を使ってください。ルートに規則の無い inbound のポートは 404 を返します。ポートのポリシーが受け付けるサーバのアドレスを並べている時、veil はそれ以外のアドレスへの接続を閉じます。
  - 次の欄は未対応です。veil は警告を 1 回出して無視します: ローカルのレート制限（`HTTPLocalRateLimitPolicy`。上限は効きません）、再試行の待ち時間、要求のヘッダでの期限と再試行の指定（`l5d-timeout` など）、成功率による障害の検出とその切り離しの上限、`Retry-After` の扱い、PeakEWMA の罰則、`authority_override`。
  - プロトコルを判別するために最初のデータを待つ時間は、ポリシーの値です（指定が無ければ 10 秒、最大 60 秒）。制御プレーンから来る期間で 365 日を超えるものは、365 日に切ります。
- プロキシ同士の取り決め（本家と混在させるのに要る）: DNS の SAN の ID で ALPN なしの mTLS、`l5d-orig-proto` による
  HTTP/1.1 → HTTP/2 の昇格、opaque transport（ALPN `transport.l5d.io/v1` と transport header）、アプリへの
  `l5d-client-id`、プロキシが作った応答の `l5d-proxy-error`。
- タスク: Automatic mTLS・Restricting Access To Services・Per-Route Policy・Retries・Timeouts・Traffic Split・
  Circuit Breaking（failure accrual）。短い有効期間の証明書の更新、制御プレーンの再起動。
  - ルートの期限: `response` は要求を全部送り終えた時点から、`request` は要求の始まりから数え、両方を設定すれば両方が
    効きます。`response` の動きは、上の Istio の `timeout` と同じです。`request` が切れると、クライアントがまだ本文を送って
    いれば 408、送り終えた後なら 504 を返します。この 504 をエンドポイントの失敗に数えるのは、
    本文の無い要求、プロキシが転送を始めたときに本文（64 KiB まで）が既に届いていた HTTP/1.1 の要求、要求の始まりから
    `request` の 1/8 までに送り終えた要求です（gRPC の単項の呼び出しは、普通はこれに入ります）。1/8 を過ぎて送り終えた本文の
    ある要求、再試行の試行、要求を送っている途中で切れたものは数えません。もっとゆっくり送る要求に応答しないエンドポイントも
    見つけるには、`response` も設定してください。どちらの期限でも「送り終えた」は、要求の全部をカーネル（HTTP/1.1 の上流）か
    HTTP/2 の接続へ渡した時点なので、上流が残りの本文を読む時間は上流の側の時間に入ります。`request` では、クライアントが
    大きい本文を速く送っても、上流の読み方が遅ければ失敗に数えることがあります。
  - failure accrual は linkerd2-proxy と同じに動きます。`max-failures` 回続けて失敗したエンドポイントには、罰の間、要求を
    送りません（罰は `min-penalty` から、探りが失敗するたびに倍で `max-penalty` まで。その `jitter-ratio` 倍までの
    ゆらぎを足します。足した合計は `max-penalty` を超えません）。罰が明けると 1 つの要求だけが探りとして届き、成功なら戻し（次の罰は `min-penalty` から）、
    失敗なら次の罰に入ります。
- 観測: `/metrics` は linkerd2-proxy と同じ名前とラベル（`request_total`・`response_total`・`response_latency_ms`・
  `tcp_*`・`control_identity_cert_expiration_timestamp_seconds`）なので `linkerd viz stat`・`edges` が動きます。4190 の
  tap（`linkerd viz tap` / `top`。tap サービスの ID からだけ受けます）。emojivoto・booksapp を全 Pod veil で動かせます。
  `/metrics` には `veil_linkerd_closed{kind="inbound|outbound|destination"}` もあります。使えるポリシーが無いために veil が
  何かを閉じている（接続やルートを断っている・エンドポイントを外している）inbound のポート・outbound の宛先・宛先のサービスの
  数です。正常なら 0 で、veil が使えるポリシーが届くと 0 に戻ります。`/ready` はこの値を見ないので、このメトリクスを監視して
  ください。制御プレーンに届かない時の警告は、ポート・宛先・試みのたびではなく、購読の種類（inbound のポリシー・outbound の
  ポリシー・エンドポイント）ごとに 1 回で、制御プレーンが応答した後にまた届かなくなった時だけ、もう 1 回出します。ポリシーが
  届いている宛先と、制御プレーンが「無い」と答えた宛先はそのまま使い、まだ答えの無い宛先への接続は閉じます。
- 管理ポート（4191。linkerd2-proxy と同じ）: `/live`・`/ready` は誰にでも答えます（kubelet のプローブ）。`/shutdown`・
  `/env.json`・`/proxy-log-level` は Pod の中（ループバック）からだけ答えます。Pod の外からの `/metrics` は管理ポートの
  inbound のポリシーで認可します（既定のポリシーを絞ったクラスタでは、本家のプロキシと同じく
  `linkerd viz allow-scrapes` でスクレイプを許可します）。
- inbound のポートはプロキシ自身のポートへ中継しません。inbound のポート（4143）へ直接来た接続は、mTLS のクライアントの
  ID と transport header があるときだけ受け、transport header がプロキシのポート（4143・4140・4190・4191）を指すものは
  断ります。

## 環境変数

| 変数 | 意味 |
|------|------|
| `VEIL_MESH_LOG` | メッシュのデータプレーンのログの水準（`trace` … `error`）。Envoy の `-l` と `LINKERD2_PROXY_LOG` より優先 |
| `VEIL_MESH_KTLS` | `1` でメッシュの mTLS に kTLS を使う（既定は無効。ノードに `tls` モジュールが無いと接続ごとにフォールバックのログが出る） |
| `VEIL_MESH_XDS_RECORD` | 受け取った Delta ADS の応答を 1 つずつ保存するディレクトリ（`NNNN-<型>.pb`。鍵を含む SDS の応答は保存しません）。istiod の xDS の設定を保存するのに使います。ルートのファイルシステムは読み取り専用なので `proxy.istio.io/config: '{"proxyMetadata": {"VEIL_MESH_XDS_RECORD": "/etc/istio/proxy/xds"}}'` で指定します |
| `VEIL_MESH_LINKERD_RECORD` | Linkerd のとき、policy と destination の制御プレーンから受け取ったメッセージを 1 つずつ保存するディレクトリ（`NNNN-<RPC>.pb`。証明書を運ぶ identity の応答は保存しません）。制御プレーンの設定を保存するのに使います。ルートのファイルシステムは読み取り専用なので、書き込めるボリュームの上を指定します。例: `/var/run/linkerd/identity/end-entity/veil-record`（このボリュームにはプロキシの秘密鍵もあるので、取り出すのはこのサブディレクトリだけにしてください） |

## 違い・制限

- 相手の証明書は常にメッシュのトラストバンドルで検証します。xDS の TLS コンテキストに `match_subject_alt_names` が無い
  （Linkerd では期待する ID が無い）ときは、そのバンドルの証明書なら何でも受け入れます。相手の認証はしますが名前での認可は
  しません（Envoy と同じ）ので、認可は RBAC・AuthorizationPolicy で行ってください。
- 上流への TLS で `match_subject_alt_names` が無いときは、サーバ証明書を SNI の名前で検査します（Envoy の
  `auto_san_validation` 相当）。SNI の名前が無い接続はトラストバンドルでだけ検証します。`trusted_ca` の無い SAN の条件は
  拒否（NACK）します（Envoy と同じです）。
- `auto_sni`・`auto_san_validation`（`upstream_http_protocol_options`。Istio は DestinationRule の TLS の `SIMPLE`・`MUTUAL` で
  `sni`・`subjectAltNames` を書かないときに付ける）のクラスタは、要求のホスト（ポートを除く）を SNI の名前にして、その名前で
  証明書を検査します（IP のホストも）。サーバ名にならないホストは接続を失敗にします。`override_auto_sni_header` は未対応です
  （`Host`・`:authority` を使います）。
- 証明書の失効リスト（検証コンテキストの `crl`。PEM をインラインかファイルで与える）は、受けたクライアント証明書と上流の
  サーバ証明書の両方で検査します。Envoy と同じく、信頼アンカーを除く連鎖の全部の証明書を、その発行者の失効リストで検査し、
  発行者の失効リストが無い証明書は失敗にします。`only_verify_leaf_cert_crl` のときは葉の証明書だけを検査します。Envoy と
  同じく、使う失効リストは証明書ごとに選びます: 証明書の発行者の失効リスト（名前が同じで、失効リストの
  authority key identifier と発行者の証明書の subject key identifier の両方があれば、それも同じもの）で、範囲が証明書を含むもののうち、今有効で、発行の時刻（`thisUpdate`）の
  最も新しいものを使います。`issuingDistributionPoint` が配布点を名指す失効リストの範囲は、CRL 配布点の合う証明書だけです。
  名指さない失効リストの範囲は、発行者の全部の証明書です。範囲が証明書を含む失効リストが無い
  とき、あっても次の更新の時刻を過ぎたものかまだ始まっていないものだけのときは、ハンドシェイクは失敗します。Envoy より
  厳しく断る場合があります。1 つの連鎖の中に名前が同じで鍵の違う CA が 2 つあり、別々の失効リストが要るとき（鍵の入れ替えの
  間の、相互に署名した CA の証明書）は、葉の証明書を発行した CA 自身が信頼アンカーでなければ断ります。配布点は URI で
  対応を決めるので、ほかの種類の名前だけで失効リストを指す証明書と、`reasons`・`cRLIssuer` のある配布点で指す証明書は断ります。
  失効リストを使えるのは、発行者の名前の符号化が証明書と同じときだけです。証明書に当てはまる最も新しい失効リストが、同じ名前を
  違う符号化（文字列の型・大文字と小文字・空白）で書いているときは、失効しているかどうかによらず、その証明書を断ります。
  そのような失効リストを受け取ると警告をログに出します。失効リストは、CA の証明書と同じ符号化の名前で発行してください。
  veil が比べられない名前（BMPString・TeletexString の値、1 つの相対識別名に複数の属性があるものなど）は同じ名前かもしれないと
  みなすので、そのような名前を持つ別の CA の新しい失効リストがあるときも、鍵の識別子で 2 つの CA を見分けられなければ断ります。
  Envoy より緩い場合も 2 つあります。信頼アンカーの失効リストは、信頼アンカーの鍵の用途に失効リストへの署名が無くても使います
  （署名は確かめます）。失効リストの authority key identifier にある発行者の名前と番号は見ません（鍵の識別子だけを比べます）。
  空（空白だけを含む）の失効リストは失効リストなしです（istio-agent は
  `ca-crl.pem` を常に送り、CA が失効リストを出していなければ空です）。読めない・解析できない失効リストのファイルと、環境変数で
  与えた失効リストは拒否（NACK）します。拒否した SDS の秘密は前の信頼アンカーと失効リストのまま動きます（拒否したクラスタの扱いは
  下に書きます）。webpki が扱わない失効リスト（版 1・差分・
  間接・理由で分けたもの）と、配布点の名前に URI の無い失効リストも拒否します。
- SDS の秘密が指す失効リストのファイルは約 5 秒ごとに確かめ、変わったファイルはその間隔ほどで効きます（空のファイルは失効
  リストを外します）。失効リストのファイルが読めずに拒否した秘密は、ファイルが変わって読めるようになったときに適用します。
  それまでは最後に受け入れた秘密が効いたままで、その秘密の失効リストのファイルも見張り続けるので、そのファイルに入った新しい
  失効は効きます。
  インラインの検証コンテキストが指すファイルは、Envoy と同じく次の LDS・CDS の更新で読み直します。
  結合した検証コンテキストの `default_validation_context` の中身のある失効リストと `only_verify_leaf_cert_crl` は拒否します。
  SDS の検証コンテキストの秘密に置いてください。
- 再開しないハンドシェイクは、検査する証明書ごとに失効リストの署名を 1 回確かめ、そのたびに失効リスト全体のハッシュを取るので、
  ハンドシェイクの費用は失効リストの大きさに比例して増えます。最近のデスクトップの CPU の 1 コアで、1 枚の証明書の検査は失効
  リストなしで約 0.04 ms、1,000 件で約 0.1 ms、100,000 件（PEM で 5 MB）で約 2 ms で、100,000 件の失効リストはメモリを最大で約
  60 MB 使います。再開したハンドシェイクは証明書を検査しません。
  信頼アンカーか失効リストが変わった後は、変わる前のセッションを再開せず、変わってから 20 秒は受け側が新しいセッションを
  保存しません。
- veil は、評価できないルートの条件・照合を「何にでも一致」とは扱いません。その条件の在るルートと、同じ仮想ホストの後ろの
  ルートは 500 を返し、仮想ホストとルートの名前を付けて NACK を返します。VirtualService では、値が空の claim の条件と、
  正規表現として読めない値（`regex: "*"` など）の claim の条件が当たります（claim が在る事を条件にするには `regex: ".+"` を
  使います）。ほかの評価できない条件・照合は、EnvoyFilter でだけ足せる物です: `tls_context`・`filter_state`・`cookies`・
  `path_match_policy`・検証済みの JWT の payload でない `dynamic_metadata`・文字列の照合の `custom`・メタデータの値の
  `null_match`・`double_match`・中身の無い規則／主体／JWT の要件の並び・JWT の規則のパスのほかの条件。これらは、それを持つ所
  （ルートとその後ろ、認可の規則、フィルタチェーン）を閉じます。
- `require_tls: EXTERNAL_ONLY`（EnvoyFilter でだけ書けます）は、その仮想ホストを閉じます。全部のルートが 500 になります（NACK）。
- 制御プレーンから来て、要求・応答に書く文字列は、設定を受け取った時に検査します。
  - ヘッダの値（ヘッダの足し込み、CORS の `allowMethods`・`allowHeaders`・`exposeHeaders`・`maxAge`、リダイレクトの
    方式、HCM の `server_name`）は、CR・LF・NUL を含められません。
  - ホスト（`rewrite.authority`、リダイレクトのホスト、Zipkin のコレクタのホスト、HBONE のトンネルのホスト名）は、
    空白・制御文字を含められません。
  - パス（`rewrite.uri`、`uriRegexRewrite` の置き換えの文字列、リダイレクトのパス、Zipkin のコレクタのパス）は、
    空白・制御文字・`#` を含められません。
  - ヘッダの足し込み（`add`・`set`。要求と応答の両方）の名前は、ヘッダ名として正しいことが必要です。`:` で始まる名前と
    `Host` は受け付けません。ホストを変えるには `rewrite.authority` を使います。
- プロキシが自分で決めるヘッダへの指定は、その操作 1 つだけを無視して、ほかの設定は当て、ログに警告を出します:
  - `Content-Length`・`Transfer-Encoding`・`Connection`・`Keep-Alive`・`Proxy-Connection`・`TE`・`Trailer`・`Upgrade` の
    足し込み・上書き
  - `Content-Length`・`Transfer-Encoding` の削除（ほかの削除は当てます）
- 検査に通らない設定は、Istio では次のように扱います。
  - ルートの動作の失敗（ヘッダの足し込み、`rewrite`、リダイレクト、ホストの書き換え、CORS の値、直接の応答の状態コード）は、
    そのルートだけを閉じます。一致する要求は 500 で答え、上流へは送らず、後ろのルートへも落としません。ルートの表の
    ほかは当て、仮想ホストとルートの名前を付けて NACK を返します。仮想ホストの値の失敗は、その仮想ホストの全部のルートを
    閉じます。
  - 一致の条件の失敗は、そのルートと、同じ仮想ホストの後ろのルートを閉じます（500。後ろのルートへは落としません）。
    ルートの表（`RouteConfiguration`）自体の値の失敗（EnvoyFilter でだけ書けます）は、表の全体を拒否（NACK）し、前の表のまま
    動きます。前の表が無ければ、そのポートの全部のホストが 404 になります。ルートの表がリスナの中に在る構成（waypoint）では、
    代わりにその表を持つフィルタチェーンを閉じます。
  - フィルタチェーンの値の失敗（`server_name`、Zipkin のコレクタ、HBONE のトンネルのホスト名）は、そのフィルタチェーンを
    閉じます。
- veil が対応しない設定と、その版の veil が知らない欄・enum の値も、同じように在る所だけを閉じます: フィルタチェーン・
  仮想ホスト・ルート・クラスタ（503）・認可の規則。知らない欄は veil より新しい istiod からも来るので、当てた版の在る
  リスナやルートの表にそのような更新が届いた時は、前の版のまま動きます（認可の規則の中の知らない欄は、その規則を閉じるだけ
  です。クラスタは次の項）。istiod より先に veil を上げてください。
- 拒否したクラスタの更新は、前の版で中継を続けず、直った版が届くまで、そのクラスタへの要求は 503 になります。例外は 2 つです。
  veil の知らない欄・enum の値の在る更新は、前の版に平文の接続が無いか、更新がどこにも TLS を求めないか、両方で相手ごとの
  平文と TLS の分かれ方が同じなら、前の版のまま動きます。失効リストのファイルを読めない更新は、クラスタの TLS に関わる設定が
  前と同じ時だけ、前の版のまま動きます。
- `transport_socket_matches` の `match` は、文字列の値だけにします。ほかの値が在るクラスタは拒否します。`ORIGINAL_DST` の
  クラスタでは、条件の無い項だけが当たります。
- 認可の規則だけを閉じた時も、リスナは当て、NACK を返します（`istioctl proxy-status` には拒否と出ます）。理由が
  「the rule never matches (ALLOW)」「the rule always matches (DENY)」だけなら、フィルタチェーンは閉じていません。影響は、
  その規則が判定を決める要求だけです（断る側にだけ広がります）。
- TLS の秘密の証明書・秘密鍵の `watched_directory` は、警告して無視します（検証コンテキストの物は拒否します）。veil は
  ディレクトリの変化を見張らず、新しい SDS の応答が届いた時か再起動で、ファイルを読み直します。TLS の秘密の失効リストの
  ファイルは、今までどおり約 5 秒ごとに変化を確かめます。
- 効かない設定が在ります。リスナの 2 つ目以降のアドレス（`additional_addresses`）は、警告をログに出すだけです。
  `connection_limit` のネットワークフィルタは、何も出さずに読み飛ばします。
- 制御プレーンが指定する TLS の版・暗号スイート・鍵交換の群（Gateway の `minProtocolVersion`・`maxProtocolVersion`・
  `cipherSuites` など）は、受け口と上流の両方の TLS に効きます。veil が話すのは TLS 1.2 と 1.3 なので、1.2 より古い最小の版は
  1.2 からになります。暗号スイートの一覧が絞るのは TLS 1.2 だけです。対応しない名前は警告して無視し、使える物が残らなければ
  TLS 1.2 を止めます（警告します）。リスナが一覧の順でスイートを選ぶのは、最大の版が TLS 1.2 で `prefer_client_ciphers` が
  指定されていない時だけです。TLS 1.3 を許す時はクライアントの順で選び、一覧は受けるスイートを絞るだけです。群は
  `X25519`・`P-256`・`P-384`・`X25519MLKEM768` です。
- 次の TLS の指定は拒否（NACK）します。その指定を持つリスナのフィルタチェーンは閉じ、クラスタは 503 を返します
  （前の版は残りません）:
  - 暗号スイートの一覧の除く指定（`!`・`-`。最小の版が TLS 1.3 の時は、veil は一覧を読みません）
  - 署名アルゴリズムの一覧（`signature_algorithms`）
  - `compliance_policies`
  - 最大の版が TLS 1.1 以下・veil の知らない版の値・最小が最大より上
  - veil が使える群の無い群の一覧
  - TLS 1.3 を許さず、対応する名前の無い暗号スイートの一覧
- Linkerd では、ルートのフィルタの値が検査に通らない時は、その規則だけを 500 にします。ポリシー全体を読めなくする失敗は、
  最初のポリシーでも更新でも、通るポリシーが届くまで、そのポート・宛先への接続を断ります。
- veil が読めない・検査しない検証の設定は拒否（NACK）します（検証なしの接続にはしません）。拒否した SDS の秘密は前の秘密の
  まま、拒否したクラスタは 503 を返し、リスナではその設定を持つフィルタチェーンを閉じます:
  - 信頼アンカーの与え方: インラインでない `trusted_ca`（ファイル・環境変数。SDS の秘密は可）、`system_root_certs`、
    `ca_certificate_provider_instance`、`watched_directory`、証明書の提供者（`validation_context_certificate_provider`・
    `validation_context_certificate_provider_instance`）、SDS の名前の無い `combined_validation_context`
  - 検査の条件: 証明書のピン留め（`verify_certificate_hash`・`verify_certificate_spki`）、
    `require_signed_certificate_timestamp`、`custom_validator_config`、`custom_handshaker`、6 以下の `max_verify_depth`、
    照合の指定を読めない SAN の条件（`custom` など）、種類が DNS・URI でない SAN の条件、`trusted_ca` の中の失効リスト
    （`crl` に置いてください）、SDS の秘密の中の SAN の条件（`default_validation_context` に置いてください）
  - `auto_sni_san_validation` は、信頼アンカーと SNI があり、SAN の条件がないときだけ使えます
  - 信頼アンカーのない下流の TLS コンテキストの `require_client_certificate`
  - `typed_config` のない TLS の `transport_socket`
- 失効リストは SDS の検証コンテキストの秘密の `crl`（`credentialName` の秘密の `ca.crl` など）に置いてください。ファイルで
  与える CA（DestinationRule・Gateway の `caCertificates`）の失効リスト（`caCrl`）には対応していません（拒否します）。
  DestinationRule の更新で `caCrl` を足すと、それを外した版が届くまで、そのクラスタへの要求は 503 になります（前が平文だった
  時も、ファイルが無い時も同じです。空のファイルは受け入れます）。
- 下流の TLS コンテキストに SAN の条件があるときは、`require_client_certificate` がなくてもクライアント証明書は必須です
  （Gateway の `OPTIONAL_MUTUAL` に `subjectAltNames` を書いた場合も同じです。任意のままにするには `subjectAltNames` を外し、
  名前は AuthorizationPolicy で絞ってください）。
- クライアント証明書の URI・DNS の SAN に、制御文字・空白・`"`・`,`・`;`・`\`・`=`・ASCII でないバイトが在ると、接続を閉じます。
  この名前は相手の身元として使い、`x-forwarded-client-cert` と `l5d-client-id` に書くためです。SPIFFE の ID と DNS 名に
  これらの文字は現れません。
- Istio の `AMBIENT_ENABLE_BAGGAGE`（waypoint）: veil は `peer_metadata` のネットワークフィルタと上流のフィルタを受け付けますが
  実行しないので、相手の `baggage` のラベルは記録しません（警告をログに出します）。
- 検証を緩める設定（`allow_expired_certificate`、`trust_chain_verification: ACCEPT_UNTRUSTED`）は効きません。期限の切れた
  証明書と、信頼しない証明書は断ります。
- 受けた `x-forwarded-client-cert` ヘッダは、相手が TLS でクライアント証明書を出したときだけ残します（`ALWAYS_FORWARD_ONLY` は
  常に残します。Envoy と同じです）。
- Linkerd: inbound のポートのポリシーが 3 秒で届かないときは、既定のポリシー（`LINKERD2_PROXY_INBOUND_DEFAULT_POLICY`）で
  認可します（ポリシー無しで中継しません）。最初のポリシーが届いても読めないときは、既定のポリシーを使わず、そのポートへの
  接続を断ります。
- Linkerd: 既定のポリシーの `cluster-authenticated`・`cluster-unauthenticated` は、クラスタの網（注入が渡す
  `LINKERD2_PROXY_POLICY_CLUSTER_NETWORKS`）の中の相手だけを許します。網の一覧が無い・読めない項が在る時と、知らない名前の
  時は `deny` として扱い、起動の時に警告を出します。`audit` は誰でも許します（監査の記録は出しません）。
  `all-authenticated`・`all-unauthenticated`・`audit` は、IPv6 の相手にも IPv4 と同じく当たります。
- Linkerd: 最初のポリシー・端点を待てる接続は、ワーカーごとに、受ける側 1,024 本・送る側 1,024 本まで、管理ポートで
  ポリシーを待てる要求は 64 本までです。超えた分は、接続は閉じ、管理ポートの要求は断ります。
- メッシュは、起動の時に開けるファイルの数の上限を hard の上限まで上げます。ファイル記述子かメモリの不足で受け付けに
  失敗した時は、100 ms 待ってからやり直し、空回りで再試行しません。
- Linkerd の制御プレーンの Pod 自身のプロキシを veil にする構成は、確かめていません。ポリシーの制御プレーンが動く前に、
  プロキシを通る外向きの接続が要る Pod は起動しません。そのポートを `config.linkerd.io/skip-outbound-ports` で外してください。
- veil が実装していない Envoy のフィルタは、任意（optional）の指定が無ければ、それを持つフィルタチェーンだけを閉じます。
  veil が読めないフィルタチェーンは、一致する接続を閉じるチェーンに置き換えてリスナを当て、理由を付けて NACK を返します。
  ほかのチェーンは当たり、動いているサイドカーの更新でも同じです（前の版で動いていたチェーンも、読めない版が届けば閉じます。
  ただし、更新に veil の知らない欄も在る時は、リスナの前の版が残ります。下に書きます）。
  `config_dump` は、当てたリスナと理由（`error_state`）を返します。istioctl が読む項目を返し、全項目ではありません。
  `config_dump` は、今拒否している受け口・クラスタ・ルートの、最後の拒否の理由も `error_state` に出します。使っている版の無い
  拒否したクラスタは `dynamic_warming_clusters` に出ます。
  このページで、リスナの中の設定（HTTP フィルタ・下流の TLS・インラインのルート）を「拒否」と書く所も、そのチェーンを閉じます
  （前の版は残りません）。
- リスナ全体を拒否（NACK）するのは、アドレス・`filter_chain_matcher`・チェーンの一致の条件を読めない時と、フィルタチェーンの外に
  veil が対応しない設定か veil の知らない欄が在る時だけです。当てた版が
  在れば、前の版のまま動きます。元の宛先で渡される送り側のリスナ（`bindToPort: false`）が、初めて届いた時に拒否されると、
  正しい版が届くか削除されるまで、その宛先への接続を閉じます（`ALLOW_ANY` でも素通しにしません）。`0.0.0.0` のリスナなら、
  そのポートの全部の宛先のうち、ほかのリスナの無いものが対象です。理由は NACK と `warn` のログに、拒否したリスナは
  `config_dump` の `error_state` に出ます。
- 次のフィルタは、警告して読み飛ばします: 観測だけの `mongo_proxy`（`delay` か `emit_dynamic_metadata` が在れば、チェーンを
  閉じます）、HTTP の `grpc_web` と `dynamic_forward_proxy`。gRPC-Web の変換は未対応で、要求はそのまま上流へ送ります。
  動的な名前解決のクラスタ（`envoy.clusters.dynamic_forward_proxy`）は拒否し、そこへのルートは 503 になります。
- 準備の判定では、拒否した SDS の秘密を届いていないものとして扱います。受け入れる版が届くまで、同じ
  `initial_fetch_timeout` の間（`0s` なら受け入れるまで）待ち続け、秘密の名前と理由を誤りとして 1 回書きます。Envoy は秘密を
  拒否すると待つのをやめ、その秘密の無いまま準備ができます。veil がわざと違えるのは、Envoy が受け入れる秘密を置き換えの
  データプレーンが拒否したとき、その秘密を使うハンドシェイクが全部失敗するからです。展開の最初のポッドを準備できていない
  ままにして、流量を受けずに展開を止めます。
- 外れ値検出（Istio）は、続けての 5xx と続けてのゲートウェイの失敗の検出だけを実装し、`splitExternalLocalOriginErrors` は
  無視します（エンドポイントに届かない失敗は、いつも失敗に数えます）。外したエンドポイントは外す時間が終わるとすぐ戻ります
  （Envoy は次の `interval` で戻します）。5xx の応答とゲートウェイの失敗を 1 つの数えで数えるので、
  `consecutiveGatewayErrors: 3` では 500・500・502 と続いても外します（Envoy は外しません）。`enforcing_*` の割合は使わず、
  回数に達した検出はいつも外し、ゲートウェイの失敗の検出は `consecutive_gateway_failure` があるときだけ動きます（Istio の
  作る設定では差は出ません）。外すかどうかはワーカーごとに決めるので、いくつものエンドポイントが同じ瞬間に失敗すると、外れた
  割合が `maxEjectionPercent` を一時的に超えることがあります。
- 外れ値検出と failure accrual は、HTTP のステータスと接続の失敗で成否を決めます。gRPC のステータスは見ないので、
  `grpc-status: 14` の付いた `200` の応答や、ヘッダの後でリセットされた応答は成功に数えます。
- failure accrual（Linkerd）: 探りが 10 秒たっても終わらなければ次の要求も探りとして送り、先に出た結果で決めます
  （linkerd2-proxy は 1 つの応答を期限なしで待ちます）。結果にするのは探りの応答だけです（linkerd2-proxy は、探りの間に
  届いた、前に送った要求の応答も結果にします）。`unified` の failure accrual の成功率の側は実装せず、
  続けての失敗の側だけを使います。
- ルートの期限（Istio・Linkerd）は、応答のヘッダが届くまでに効きます。応答の本文にかかる時間は制限しません。
- サービスの全部のエンドポイントが外れているとき、veil はその 1 つへ要求を送り続けます。linkerd2-proxy と、Istio が既定で
  パニックのしきい値を 0 にする（`minHealthPercent`）Envoy は、要求を失敗させます。
- X.509 v1 のクライアント証明書は受け付けません（webpki）。Envoy（BoringSSL）は受け付けます。メッシュが発行する証明書は v3 です。
- メッシュのリスナーは要求の本文の大きさを制限しません（Envoy も、本文を貯めるフィルタが無ければ同じです）。
  `[route.security] max_request_body_size` は veil 自身のルートのもので、メッシュのデータプレーンには効きません。
  本文を読む前にローカルの応答（RBAC の拒否など）を返すときは、先に本文を読み捨てます。1 MiB までは読み捨てて接続を保ち、
  それを超える本文では応答の後に接続を閉じます。
- ztunnel（ambient の L4）は置き換えません。Linkerd のマルチクラスタのゲートウェイ（`authority_override`）と、古い
  `ServiceProfile` のルート（`GetProfile`）は使いません（現在の `HTTPRoute` のポリシーを使います）。
- tap のイベントは要求が終わったときに出します（1 本の要求の 3 つのイベントは同じ時刻を持ちます）。
- `ext_authz`（Istio の AuthorizationPolicy の `CUSTOM`）は未対応です。それを要るフィルタチェーンは閉じます。
- ambient の waypoint は whoami のワークロードで試しました（bookinfo ではありません）。透過転送は kind の Pod の中（istio-init /
  linkerd-init の iptables）で試しました（手元の network namespace ではありません）。
- ルート単位の要求のタイムアウト・条件付きリトライ・ミラー・フォルトの遅延はメッシュだけにあります。メッシュ無しの TOML の
  ルートにはまだありません。

## 性能

kind の上で fortio で測りました（クライアントとサーバの両側のプロキシ、
交互のラウンド、4 コアのノード、プロキシの concurrency は 2）。

| 経路 | 本家 | veil |
|------|-----:|-----:|
| Istio のサイドカー、HTTP/1.1 の最大（rps） / 1,000 rps の p99 | 3,221 / 11.7 ms | 6,732 / 5.3 ms |
| Istio のサイドカー、要求あたりの CPU（両側） | 685 µs | 280 µs |
| Istio のゲートウェイ（Gateway API）、HTTP/1.1 の最大（rps） | 5,597 | 11,125 |
| Linkerd のサイドカー、HTTP/1.1 の最大（rps） / gRPC の最大（rps） | 4,109 / 2,835 | 7,261 / 4,814 |

## 試験

`tools/k8s/` の E2E の台本（Istio・Linkerd の試験の `stock`・`veil`・`mixed` の動かし方、性能の計測、Gateway API の conformance、
保存した xDS のフィクスチャ）と回し方は [テスト](testing.md#機能別の-e2e-スクリプト) にあります。kind・kubectl・istioctl・linkerd が要ります。
