# ヘルパークレート `veil-proxy-kit`（Rust）

[← ドキュメント目次](README.md) · [English](../library-kit.md) · [API サーバライブラリ](library.md)

`veil-proxy-kit`（ライブラリ名 `veil_kit`）は、[API サーバライブラリ](library.md) の上に、Web API でよく使う部品を足します:
Cookie・リダイレクト・静的ファイル・CORS・認証（Basic・API キー・JWT）・セッション・HTTP と gRPC のクライアントの補助・
GraphQL・依存性注入・バックグラウンドタスク。veil とは別のクレートで、プロキシのバイナリ・veil の既定の feature・`full*` には
入りません。重い依存（async-graphql・prost）は kit の feature の後ろにあります。

Python では、パッケージ `veil-api-kit`（`import veil_kit`）が同じ部品を FastAPI と同じ名前で持ちます。
[library.md#python](library.md#python) と `veil-api` の文書（<https://veil-api.readthedocs.io> の「Kit」）を見てください。

```toml
[dependencies]
veil = { package = "veil-proxy", version = "0.11", default-features = false, features = ["full", "api"] }
veil-kit = { package = "veil-proxy-kit", version = "0.11", features = ["full"] }
```

| モジュール | feature | 内容 |
|---|---|---|
| `cookie` | `cookie`（既定） | `CookieJar` 抽出子、`Cookie`（`Secure`・`HttpOnly`・`SameSite`・`Max-Age`・`Partitioned`、RFC 6265bis の検査、`__Secure-`・`__Host-` の接頭辞）、`SignedCookieJar`（HMAC-SHA256）、`PrivateCookieJar`（AES-256-GCM）、鍵の入れ替えのできる `Key` |
| `redirect` | 常に | `Redirect::to / see_other / temporary / permanent / moved`、開いたリダイレクトを防ぐ `Redirect::safe(url, allowed_hosts)` |
| `serve` | 常に | `serve::dir(prefix, dir)`（veil のファイル配信）、ハンドラから 1 ファイルを返す `serve::file(path, max)` |
| `cors` | `cors`（既定） | プリフライトに自動で答える CORS のミドルウェア `Cors` |
| `auth` | `auth`（既定）・`jwt` | `BasicAuth`・`BearerToken`・`ApiKey<H>`・`Jwt<Claims>`・`Principal`・`Auth<T>`・`authenticate`・`require`・`OAuth2PasswordBearer` |
| `session` | `session` | `Sessions`（暗号化 Cookie かサーバ側の保存先）、`Session` 抽出子、`MemoryStore`、`SessionStore` |
| `client` | 常に | `veil::api::client` の再公開、`get_json`・`post_json`・`retry` |
| `grpc` | `grpc` | `ProstCodec`・`connect`・`Balanced`（ラウンドロビンと切り替え） |
| `graphql` | `graphql`・`graphiql` | async-graphql 7 を HTTP・SSE・WebSocket（`graphql-transport-ws`・`graphql-ws`）で |
| `di` | `di`（既定） | `Container`（singleton・scoped・transient）、`Dep<T>`、`Resolver`、実行中の差し替え |
| `tasks` | `tasks`（既定）・`cron` | `BackgroundTasks`（応答の後）、`Tasks::spawn / every / cron` |
| `full` | – | 上の全部 |

例は [`examples/api/rust-kit`](../../../examples/api/rust-kit/)（全モジュール。gRPC のサーバとクライアント、GraphQL の
サブスクリプションを含む）と、同じことを tower-http だけで行う [`examples/api/rust-tower-recipes`](../../../examples/api/rust-tower-recipes/)。
どちらも `tests/api/library_e2e.sh kit` で動かしています。

## 抽出子とプラグイン

kit の抽出子は veil のものと同じくハンドラの引数に書きます。`#[veil::route]` のマクロは型名で見分けます
（`CookieJar`・`SignedCookieJar`・`PrivateCookieJar`・`BasicAuth`・`BearerToken`・`ApiKey`・`Jwt`・`Auth`・`MaybeAuth`・
`Session`・`Dep`・`BackgroundTasks`）。別の名前で `veil::api::FromRequestAsync` を実装した型には、引数の前に `#[inject]` を書きます:

```rust
struct UserAgent(String);
impl veil::api::FromRequestAsync for UserAgent {
    async fn from_request_async(req: &Request) -> Result<Self, Response> {
        Ok(UserAgent(req.header("user-agent").unwrap_or("-").into()))
    }
}

#[veil::route(path = "/me", method = "GET")]
async fn me(user: Auth<Principal>, #[inject] ua: UserAgent) -> String { .. }
```

ミドルウェアとフックは `App::with(plugin)`（`Cors`・`Container`・`Tasks`・`Sessions`・`serve::dir(..)`・`graphql::mount(..)`）で、
`auth` の関数は `App::wrap_on(prefix, ..)` で入れます。

## Cookie とリダイレクト

```rust
use veil_kit::cookie::{Cookie, CookieJar, Key, ResponseCookieExt, SameSite, SignedCookieJar};

#[veil::route(path = "/visit", method = "GET")]
async fn visit(jar: CookieJar) -> Response {
    let n: u32 = jar.get("visits").and_then(|v| v.parse().ok()).unwrap_or(0) + 1;
    Response::text(format!("visit {}", n))
        .with_cookie(Cookie::new("visits", n.to_string()).http_only(true).same_site(SameSite::Lax))
}

#[veil::route(path = "/who", method = "GET")]
async fn who(jar: SignedCookieJar) -> String { jar.get("user").unwrap_or_default() }

App::new().state(Key::derive_from(secret_bytes)?)   // 署名付き・暗号化の jar は App::state から鍵を読む
```

- `CookieJar` は `Cookie` ヘッダを 1 回だけ走査します。値はヘッダの切り出し（`Bytes`）で、複製しません。
- `Cookie::to_header()` は不正な名前・値（CR/LF・`;`・空白）を拒み、`__Secure-`・`__Host-` の接頭辞の条件を守らせ、
  `Max-Age` を 400 日で打ち切ります。`SameSite::None`・`partitioned(true)` は `Secure` を足します。`with_cookie` は不正な Cookie を
  送らずにログへ出します。
- 鍵は `Key::from(&[u8; 64])`（署名 32 バイト・暗号 32 バイト）、`Key::derive_from(secret)`（32 バイト以上）、`Key::generate()`。
  `key.with_fallback(&old)` で古い鍵の Cookie も受け付けます。
- 署名付きの値は `base64url(HMAC-SHA256(name=value)).value`、暗号化の値は名前を関連データにした AES-256-GCM なので、
  Cookie を別の名前へ移せません。暗号は veil の TLS と同じプロバイダの crate（aws-lc-rs、OpenBSD・NetBSD は ring）。

`Redirect` は `IntoResponse` を実装しています。`Redirect::safe(next, &["app.example.com"])` は、`next` が自サイトのパス
（`//host`・`/\host` でない）か、ホストが一覧にある `http(s)` の URL（ユーザー情報付きは拒否）のときだけ `Some` を返します。

## 静的ファイル

`serve::dir("/assets", "/srv/www")` は既定の設定の `App::serve_dir` です: `open_file_cache` と `static_file_cache` を付けた
`type = "File"` のルートで、要求はハンドラを通りません。sendfile・kTLS・Range・ETag がプロキシと同じく効きます。
`precompressed`（例: `vec!["br".into(), "gzip".into()]`）は事前圧縮した `.br`・`.gz`・`.zst` の兄弟を返し、`compression` は
HTTP/1.1・HTTP/2・HTTP/3 でファイルをその場で圧縮します。
`serve::dir_with(prefix, dir, ServeOptions { .. })` は `index`・`mode`・2 つのキャッシュ・`compression`・`precompressed`・その他のルートのキーを
取ります。File バックエンドには SPA のフォールバックがありません。必要なら `index.html` を返すルートをハンドラで書いてください。

`serve::file(path, max_size).await` はファイル 1 個をファイル用の offload のプールで読み、拡張子からメディアタイプを決めて返します
（無ければ 404、403、413）。ハンドラが選ぶ小さなファイル向けで、検査していない要求のパスには使わないでください。

## CORS

```rust
App::new().with(
    Cors::new()
        .allow_origins(["https://app.example.com", "https://*.example.org"])
        .allow_methods(["GET", "POST"])
        .allow_headers(["content-type", "authorization"])
        .allow_credentials(true)
        .max_age(Duration::from_secs(600))
        .on("/api"),
)
```

- プリフライト（`Access-Control-Request-Method` 付きの `OPTIONS`）にはミドルウェアが 204 で答えます。プリフライトが届くよう、
  プラグインは接頭辞の下に `OPTIONS` の受け皿のルートも登録します。
- Origin は完全一致か、先頭の `*.` 1 段（サブドメインだけ）で照合します。他の Origin には CORS のヘッダを付けません。
- `allow_any_origin()` と `allow_credentials(true)` の組み合わせは起動時のエラーです（スキームの無い Origin も）。
- ヘッダの値は起動時に 1 回だけ組み立てます。すべての Origin を許すとき以外は `Vary: Origin` を足します。
- プロキシのルートの `[route.traffic.cors]` とは別物です。同じパスに両方を設定しないでください。

## 認証と認可

```rust
use veil_kit::auth::{authenticate, require, Auth, BearerToken, Principal};
use veil_kit::auth::jwt::{Claims, Jwt, JwtKey, JwtVerifier};

App::new()
    .state(JwtVerifier::new([JwtKey::hs256(secret)]).issuer("https://auth.example.com").audience("api"))
    .wrap_on("/admin", require(|p: &Principal| p.has_scope("admin")))
    .wrap_on("/", authenticate(|req: &Request| {
        let Ok(t) = BearerToken::from_headers(req) else { return Ok(None) };
        let v = req.state::<JwtVerifier>().unwrap();
        Ok(v.verify::<Claims>(&t.0).ok().map(|c| c.to_principal()))
    }))
```

- `BasicAuth`（`matches(user, password)` は定数時間で比べる）・`BearerToken`・`ApiKey`（`x-api-key`、`KeyHeader` の型で任意のヘッダ。
  `is_one_of(&keys)`）: 無ければ `WWW-Authenticate` 付きの 401。
- `authenticate(f)` は `f` が返した主体を要求の拡張領域（`Request::extensions()`）に置き、`Auth<T>` がそれを読みます（無ければ 401）。
  `MaybeAuth<T>` は省略可。`require(check)` は主体が無ければ 401、条件を満たさなければ 403。後に登録したミドルウェアが先に動くので、
  `require` を `authenticate` より先に登録します。
- `Jwt<C>`（feature `jwt`）は `App::state` の `JwtVerifier` で `Authorization: Bearer` を検証します: `HS256/384/512`・
  `RS256/384/512`・`PS256/384/512`・`ES256`・`ES384`・`EdDSA`。鍵ごとにアルゴリズムが決まり（`alg` が違うトークンは拒否。`none` は
  通らない）、`kid` で鍵を選び、`exp`・`nbf` は 60 秒の猶予、`iss` は設定したときに検査し、`aud` は設定した受け手を含むこと（受け手を設定していなければ `aud` の付いた
  トークンは別のサービス向けとして `BadAudience`。PyJWT と同じです。`.verify_audience(false)` で検査を外せます）。
  `exp` は必須（無ければ `JwtError::MissingClaim("exp")`。`.require_exp(false)` で受ける）で、数値でない `exp`・`nbf` は `Malformed` です。鍵は秘密・PEM（`PUBLIC KEY`・
  `RSA PUBLIC KEY`）・JWK・JWK Set から作れ、`verifier.refresh_jwks(&client, url).await` で入れ替えます（定期に行うには `Tasks::every` を使います）。
  `encode_hmac` は HMAC のトークンを発行します。`jsonwebtoken` に依存せず、検証は TLS のプロバイダの crate で行います。
- `OAuth2PasswordBearer::new("/token")` はベアラートークンを読み、OpenAPI の `securitySchemes` の項目（`security_scheme()`）を返します。
  veil が生成する OpenAPI へ自動では入りません。

## セッション

```rust
App::new().with(Sessions::new(Key::from(&material)).store(MemoryStore::new()).on("/app"))

#[veil::route(path = "/app/count", method = "GET")]
async fn count(session: Session) -> String {
    let n: u64 = session.get("n").unwrap_or(0) + 1;
    session.insert("n", n);
    n.to_string()
}
```

保存先が無ければセッション全体が暗号化された 1 個の Cookie です（`veil_session`、`HttpOnly`・`Secure`・`SameSite=Lax`、24 時間、
約 4 KB まで）。`store(..)` を付けると Cookie には署名付きの乱数の ID だけが入り、データはサーバに残ります。`SessionStore` は同期の
trait です（ワーカーの上で呼ぶので短く）。ログインの後は `cycle_id()`、ログアウトでは `destroy()`。Cookie はセッションが変わったときだけ
送ります。

暗号化した Cookie には期限（`ttl`）が入り、サーバが検査するので、クライアントが持ち続けた複製も `ttl` を過ぎれば使えません。
ただしそれより前に失効させることはできません（`destroy()` の後も、その前に保存された複製は期限まで通ります）。失効が要るなら
保存先を使います。`MemoryStore` は期限切れを 1 分ごとに捨て、最大 `max_entries`（既定 100 000）件まで持ちます（一杯になったら
期限の近い 1 割を捨てる）。

## HTTP クライアント

`veil::api::client` は veil 本体の一部（feature `handler`）で、kit は便利関数付きで再公開します。

```rust
use veil::api::client::{Client, Http2};
let client = Client::builder().http2(Http2::Auto).timeout(Duration::from_secs(5)).build()?;
let res = client.post("https://api.example.com/v1/items").json(&item).send().await?;
let created: Item = res.error_for_status()?.json()?;
```

- ワーカーのランタイムの上で動き（ハンドラ・タスクから呼ぶ）、プロキシの上流の部品を使います: 名前解決は相手の応答を待つ仕事のプール、TLS は
  上流の TLS クライアント（信頼アンカーは `[tls_client] ca`、または `ClientBuilder::ca(["system", "/etc/ssl/my-ca.pem"])`。mTLS は
  `client_cert(cert, key)`）、HTTP/2 は多重化された上流の接続。
- `Http2::Auto`（既定）: HTTPS は ALPN で `h2` と `http/1.1` を申し出、平文の HTTP は HTTP/1.1。`Http2::On`: TLS の上の h2、
  平文の TCP は prior knowledge の h2c。`Http2::Off`: HTTP/1.1。
- `ClientBuilder::unix_sockets(true)` で作ったクライアントは `http://unix:/run/app.sock:/path` で Unix ソケットへ届きます（既定は無効です。
  利用者から受けた URL でローカルのソケットへ届かないようにするためです）。制御文字（CR・LF 等）を含むメソッド・ヘッダ・URL は要求に書かず、
  `ErrorKind::Encode`・`ErrorKind::Url` の失敗にします。
- HTTP/1.1 の接続はワーカーごとにプールします（`pool_idle_timeout`、既定 60 秒）。プールの接続が切れていた冪等な要求は、新しい接続で
  1 回だけ送り直します。
- 本文は全部読みます（`max_response_size`、既定 64 MiB）。エラーには `kind()`（`Connect`・`Timeout`・`Protocol`・`Status` 等）があり、
  502・504 の `Response` に変換できます（本文は `Bad Gateway` / `Gateway Timeout` だけです。詳細はエラー自体をログに出してください。
  エラーの文に URL のクエリ・userinfo は入りません）。
- クライアントは起動時に作ってください。独自の CA・クライアント証明書はクライアントを作るときにディスクから読みます。

`veil_kit::client::{get_json, post_json, retry}` は JSON の往復と、接続エラー・タイムアウト・502〜504 での指数バックオフの再試行を足します。

## gRPC クライアント

`veil-build` は `<service>_client` のモジュールも生成します（`Builder::build_client(false)` で止める）:

```rust
use hello::greeter_client::GreeterClient;
let c = GreeterClient::connect("http://127.0.0.1:50051")?;           // https:// は TLS の上の h2
let reply = c.say_hello(HelloRequest { name: "veil".into() }).await?;  // Response<HelloReply>
let mut s = c.count_up(CountRequest { count: 3 }).await?.into_inner(); // ClientStreaming<CountReply>
while let Some(m) = s.message().await? { .. }
let sum = c.sum(futures::stream::iter(numbers)).await?;               // Stream + Unpin なら何でも
```

クライアントは `veil::api::grpc::Channel`（`Channel::connect(url)`、またはクライアントの TLS の設定を使う
`Channel::with_client(&client, url)`）の薄い層で、HTTP/2 のクライアントの上で unary と 3 種のストリーミングを運びます: 双方向の
メタデータ（`Request::with_metadata`・`Response::metadata()`・`trailers()`）、期限（`Request::with_timeout`・`Channel::timeout`。
`grpc-timeout` で送る）、メッセージの圧縮（`Channel::compression`）、`grpc-status`・`grpc-message` からの `Status`。kit の
`grpc::Balanced` は呼び出しを複数のチャネルへ分け、`UNAVAILABLE` の unary を次のチャネルで送り直します。

## GraphQL

```rust
let schema = Schema::build(Query, Mutation, Subscription).finish();
App::new().with(veil_kit::graphql::mount("/graphql", schema))
```

`POST`（単発とバッチ。`Content-Type` は `application/json` に限り、他は 415）と `GET`（問い合わせとサブスクリプション。
`GET` の mutation は `Allow: POST` 付きの 405。他サイトのリンクや `SameSite=Lax` の Cookie で mutation を実行させません。
解析できる文書の無い `GET` は 400 なので、persisted query のハッシュは `POST` で送る）、受け付けるなら
`application/graphql-response+json`、SSE（`Accept: text/event-stream`）と WebSocket（`graphql-transport-ws`・
`graphql-ws`、HTTP/1.1）のサブスクリプション、`graphiql` feature ではブラウザの `GET` に GraphiQL（ページはスクリプトを CDN から
読む）。kit は async-graphql 7 に固定しています。

ブラウザは別のサイトの WebSocket のハンドシェイクにも Cookie を付け、ページは結果を読めるので、`Origin` の付いた WebSocket の
ハンドシェイクは `Host` と同じホスト・ポートからだけ受けます（他は 403。`Origin` を送らないブラウザ以外のクライアントは
受けます）。別のオリジンのフロントエンドは `veil_kit::graphql::mount_with_origins("/graphql", schema, &["https://app.example"])`
で並べます。`Cors` のプラグインは WebSocket のハンドシェイクには効きません。

## 依存性注入

```rust
let di = Container::new()
    .singleton(|_r: Resolver| async { Ok(Pool::connect("postgres://db").await?) })
    .scoped(|r: Resolver| async move {
        let pool = r.get::<Pool>().await?;
        let user = r.extract::<Auth<Principal>>().await?;
        Ok(Repo::for_user(pool, user))
    })
    .transient(|_r: Resolver| async { Ok(RequestTimer::start()) });
App::new().with(di)

#[veil::route(path = "/items", method = "GET")]
async fn items(repo: Dep<Repo>) -> Json<Vec<Item>> { .. }
```

- `singleton` は最初に使うときに作ります（`value(v)` は作ってある値を登録）。`scoped` は要求ごとに 1 回作り（要求の拡張領域に置き、
  その要求のすべての `Dep` で共有）、`transient` は毎回作ります。
- `container.replace::<T, _, _>(provider)`・`replace_value(v)` はサーバの実行中に提供者を差し替えます（試験・設定のリロード）。
  処理中の要求は古い提供者で終わります。差し替えるにはコンテナの clone を持っておきます。
- スロットは提供者の登録時に作り、起動時に凍結します。要求ごとの処理は不変の表を 1 回引く・`ArcSwap` の load・提供者の呼び出しです。
  依存の循環は最初に解決したときに報告します（500、ログ）。提供者のエラー（`DiError`）は 500 の応答になり、理由はログに出ます。

## バックグラウンドタスク

```rust
#[veil::route(path = "/signup", method = "POST")]
async fn signup(tasks: BackgroundTasks) -> &'static str {
    tasks.add(async { send_welcome_mail().await });
    tasks.add_blocking(|| write_audit_log());
    "ok"
}

App::new().with(
    Tasks::new()
        .every(Duration::from_secs(60), || async { refresh_cache().await })
        .cron("0 */5 * * * *", || async { report().await })?   // feature cron、UTC
        .spawn(|| async { consume_queue().await }),
)
```

- `BackgroundTasks` の仕事は応答を送った後（HTTP/1.1 は書き終えた後、HTTP/2・HTTP/3 は最後のフレームを積んだ後）に
  `Response::after_send` で動きます。`add` はワーカーで spawn し、`add_blocking` はハンドラ用のプールを使います。`Tasks` のプラグインが
  必要で、そのミドルウェア（`/`、または `background_on(prefix)`）は要求ごとに小さな確保を 1 回します。
- アプリのタスクは最初に起動したワーカー（`on_all_workers()` なら全ワーカー）で動き、`every` は最大 10% のゆらぎで始まり、重ならず、
  panic を捕まえてログへ出し、graceful shutdown の開始で止まります（実行中の 1 回は中断しません）。cron の式は 6 項目
  （`秒 分 時 日 月 曜日`）か 5 項目で、`*`・数・範囲・列挙・刻みが使えます。

## tower を使う場合

[`examples/api/rust-tower-recipes`](../../../examples/api/rust-tower-recipes/) は同じことを tower-http と `App::layer`・`layer_on` で行います:
`CorsLayer`（プリフライトが届くよう `OPTIONS` の受け皿のルート付き）、`SetResponseHeaderLayer`、ベアラートークンの
`ValidateRequestHeaderLayer::custom`、ヘッダだけで書く Cookie とリダイレクト、`veil::tokio`（`tokio` を shim に差し替え）の上で
`App::tokio_service` に載せた `ServeDir` と、推奨の `App::serve_dir`。tower-cookies の `Cookies` は `http` の要求の拡張領域にあり、
veil のハンドラには届きません。

## C（`libveil_kit`）

クレート `veil-capi-helpers` は `libveil_kit`（`.so`・`.dylib`・`.dll` と静的ライブラリ）とヘッダ
[`veil_kit.h`](../../../crates/veil-capi-helpers/include/veil_kit.h) を作ります。[`libveil`](library.md#c-api) の C API をすべて含み、
その上に `veil_kit_*` の補助を足したものなので、プログラムは 2 つのライブラリの **どちらか 1 つ** とリンクします（両方は不可）。
Cookie・署名付き/暗号化 Cookie・セッションは Rust の kit と 1 バイトも違わない形式で（同じ秘密から導いた同じ `Key` で互いの
Cookie を読めます）、HS256・RS256・ES256 のトークンは片方が発行したものをもう片方で検証できます。

```sh
cargo build -p veil-capi-helpers --release      # target/release/libveil_kit.{so,a}
cc app.c -Icrates/veil-capi/include -Icrates/veil-capi-helpers/include -Ltarget/release -lveil_kit -lpthread -ldl -lm
```

| 分野 | 関数 |
|---|---|
| Cookie | `veil_kit_cookie_get`、`veil_kit_set_cookie`（`veil_kit_cookie_t`: path・domain・`Max-Age`・`Secure`・`HttpOnly`・`SameSite`・`Partitioned`）、`veil_kit_remove_cookie` |
| 鍵・署名付き/暗号化 Cookie | `veil_kit_key_derive / from / generate / add_fallback / free`、`veil_kit_signed_get / set`（HMAC-SHA256）、`veil_kit_private_get / set`（AES-256-GCM） |
| セッション | `veil_kit_sessions_install`（`veil_kit_sessions_t`: 接頭辞・Cookie 名・寿命・メモリ保存）、`veil_kit_session_get / get_str / set / set_str / remove / clear / destroy / cycle_id` |
| 資格情報 | `veil_kit_basic_auth`、`veil_kit_basic_matches`、`veil_kit_bearer`、`veil_kit_api_key`、`veil_kit_api_key_matches`（定数時間）、`veil_kit_unauthorized` |
| 主体（Principal） | `veil_kit_principal_new / add_scope / add_role / set_attributes / free`、`veil_kit_set_principal`、`veil_kit_principal`、`veil_kit_principal_subject / has_scope / has_role / attributes`、`veil_kit_require_scope` |
| JWT | `veil_kit_jwt_verifier_new / add_hmac / add_pem / add_jwks / set_jwks / issuer / audience / verify_audience / require_exp / leeway / free`、`veil_kit_jwt_verify`、`veil_kit_jwt_encode_hmac`、`veil_kit_jwt_authenticate` |
| リダイレクト・ファイル | `veil_kit_redirect`、`veil_kit_redirect_safe`（オープンリダイレクト対策）、`veil_kit_send_file` |
| 小物 | `veil_kit_form_get`、`veil_kit_error`（`{"detail": ...}`）、`veil_kit_json_string`、`veil_kit_oauth2_security_scheme`、`veil_kit_free`、`veil_kit_version` |
| タスク | `veil_kit_every`、`veil_kit_cron`（ハンドラ用プールで動くアプリのタスク。応答の後の処理は `libveil` の `veil_response_after_send`） |
| ルート表 | `veil_kit_route_t`、`VEIL_KIT_GET / POST / PUT / PATCH / DELETE`、`veil_kit_register_all`（ヘッダだけ） |
| 依存性注入 | `veil_kit_di_new / free / register / value / override / override_value / get`（文字列の鍵。`VEIL_KIT_DI_SINGLETON`・`_SCOPED`（要求ごと）・`_TRANSIENT`。工場は他の鍵を取り出せ、循環は誤り） |
| HTTP クライアント | `veil_kit_client_get_json`、`veil_kit_client_post_json`（2xx と JSON の本文。違えば応答を残したまま `VEIL_KIT_ERR_STATUS`・`VEIL_KIT_ERR_JSON`）、`veil_kit_client_send_retry` / `_async`（`veil_kit_retry_t`: 回数・指数バックオフ・502/503/504） |
| gRPC | `veil_kit_grpc_balanced_new / pick / unary / unary_async / free`（順番に回し、単項が `UNAVAILABLE` で失敗したら次のサーバ） |
| GraphQL | `veil_kit_graphql`（トランスポートだけです。実行器は C のコールバック）、`veil_kit_graphql_query / operation_name / variables / extensions / request / set_result` |
| 試験 | `veil_kit_test_new / free / request / get / post_json / header / set_cookie / cookie / clear_cookies`（`veil_test_*` + Cookie の入れ物・既定のヘッダ） |
| JSON の書き出し | `veil_kit_jw_t`、`veil_kit_jw_object / array / end / key / string / string_n / int / double / bool / null / json`（ヘッダだけ） |

CORS・静的ディレクトリ・ミドルウェア・要求ごとの値・ライフサイクルのフック・WebSocket のサブプロトコル・gRPC リフレクションは
`libveil` 自体にあります（`veil_config_cors`、`veil_config_serve_dir`、`veil_register_middleware`、`veil_request_set_local`、
`veil_config_on_startup / on_shutdown / on_worker_start`、`veil_ws_accept_ex`、`veil_grpc_reflection`。[library.md](library.md#c-api) を参照）。

- C のミドルウェアと kit のガードは、ハンドラと同じ呼び出しの中でハンドラ用プールで動きます。最後に登録したミドルウェアが
  最初に動くので、同じ接頭辞では `veil_kit_require_scope` を `veil_kit_jwt_authenticate` より先に登録します。
  `veil_kit_jwt_authenticate` はトークンが無い・不正なとき `WWW-Authenticate: Bearer` 付きの 401 を返し（`VEIL_KIT_JWT_OPTIONAL`
  では無いときは通す）、`sub`・`scope` / `scp`・`roles` から主体を設定します。
- `veil_kit_free` で解放しない文字列（`veil_kit_cookie_get`・`veil_kit_session_get`・`veil_kit_form_get` など）は NUL 終端されず
  （長さを使う）、コールバックが戻るまで有効です。「`veil_kit_free` で解放する」とある文字列は NUL 終端で、呼び出し側のものです。
- `veil_kit_send_file` はコールバックの中でファイルを読むので `VEIL_ROUTE_INLINE` のルートでは拒否されます。ディレクトリは
  `veil_config_serve_dir` で出します。
- サンプル [`examples/api/c-kit`](../../../examples/api/c-kit/) は全分野を使い、`tests/api/library_e2e.sh c-kit` が動かします
  （Cookie とトークンは独立した実装とも突き合わせます）。
- HTTP・gRPC のクライアント、遅延応答、JSON 本文の検証（422）、ソケットを開かない試験は `libveil` にあります
  （`veil_client_*`・`veil_grpc_channel_*`・`veil_response_defer`・`veil_register_route_ex2`・`veil_test_*`。
  [library.md](library.md#c-api)）。kit のクライアントの補助と `Balanced` はその上にあり、同じ規則に従います: 待つ形は
  ワーカーでは `VEIL_ERR_STATE`、`_async` の形はハンドラ用プールで呼び返します。
- C には型が無いので、依存性注入の鍵は文字列、値は解放関数（省略可）付きの `void *` です。singleton と値はコンテナと
  同じだけ生き、scoped と transient は要求の終わりに解放します。`veil_kit_di_override` は試験で登録を差し替えます
  （`Container::replace` と同じ）。
- `veil_kit_grpc_balanced_*` は `veil_kit::grpc::Balanced` と同じ規則です（順番に回し、`UNAVAILABLE` なら 1 サーバにつき
  1 回まで次へ）。メッセージはバイト列なのでコーデックの引数はありません。`pick` はストリーミングの呼び出し用のチャネルを返します。
- GraphQL: C には GraphQL の実行器が無いので、`veil_kit_graphql` は Rust の kit の `mount` の HTTP のトランスポートで、
  実行器はコールバックです（クエリ・操作名・変数の JSON のテキストを受け取り、結果の JSON を設定する）。HTTP の規則は
  同じです: `POST` は JSON だけ（違えば 415）でバッチも受け、`GET` はクエリ文字列で mutation は 405（操作を選べない文書は
  400）、`Accept` で
  `application/graphql-response+json` を選び、`text/event-stream` には GraphQL over SSE で結果を返し、有効にすれば
  GraphiQL を出します。サブスクリプションには実行器からの結果の列が要るので、いちばん近いものとして `upgrade` を
  用意しました: そのパスの WebSocket のアップグレードを C のハンドラへ回し、`veil_ws_accept_ex` で
  `graphql-transport-ws` を受けて結果を送ります（Cookie で認証するならオプションの `origins` を設定します。ブラウザは
  別のサイトのハンドシェイクにも Cookie を付けます）。
- JSON の書き出しはヘッダだけ（ライブラリは確保しない）で、文字列をエスケープし、カンマを入れ、確保の失敗・深すぎる入れ子・
  対応しない `end` を `failed` で知らせます。
- 配布: ライブラリのアーカイブ（`packaging/scripts/build-lib.sh`）は `libveil` の隣に `libveil_kit` と `veil_kit.h` を入れ、
  pkg-config の `veil-kit.pc`（`libveil_kit` が `veil` を含むので `Requires: veil` にしない）と CMake のターゲット
  `veil::kit`・`veil::kit_static` を付けます。
