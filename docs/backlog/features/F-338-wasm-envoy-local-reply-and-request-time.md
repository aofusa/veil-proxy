# F-338: Proxy-Wasm の Envoy との互換を確かめる（ローカル応答が応答の段を通るか・`request.time` と数値のプロパティの形式）

**状態: 段階 A 実装済み（2026-12-06、feat/v0120-wasm-envoy-compat。数値・時刻のプロパティを Envoy の形式にし、`request.url_path` から
クエリを除いた）。段階 B（ローカル応答を応答の段に通す。下の D1）は利用者の判断待ち。[F-327](F-327-proxy-wasm-path-cost.md) の調査で
見つけた（2026-11-26）**

拡張性の方針（Envoy の Proxy-Wasm で動くフィルタがそのまま veil で動く。F-327）に関わる違い。Envoy の動きを版を固定したソースで
確かめ、違うものは直すか、直さない理由をガイド（英日）に書く。

## 候補（起票のとき）

1. **ローカル応答が応答の段を通るか**: Envoy はローカル応答も応答の段（`proxy_on_response_headers` 等）を通す。veil は通さない。
2. **`request.time` の値**: veil は呼んだときの時刻を秒の 10 進の文字列で返していた。Envoy は要求の最初のバイトを受けた時刻。
3. **数値の型のプロパティ**: Envoy は `response.code`・`request.total_size` 等を 8 バイトのリトルエンディアンの整数で渡す。veil は
   10 進の文字列だった。

## Envoy v1.36.0 で確かめた動き

ソースはタグ v1.36.0 で読んだ（比べるために v1.34.0 の 2 ファイルも。下の「出典」）。

- **値の形**（`source/extensions/common/wasm/context.cc` の `serializeValue`）: 文字列はそのバイト列。`kInt64`・`kUint64` は
  `int64_t`・`uint64_t` の 8 バイトをそのまま（リトルエンディアンのホスト）。`kTimestamp` は `absl::ToUnixNanos` の int64、`kDuration` は
  `absl::ToInt64Nanoseconds` の int64（どちらも 8 バイト）。`docs/root/intro/arch_overview/advanced/attributes.rst` も「integers are
  passed as 64 bits directly, timestamps and durations are approximated to nano-seconds」。
- **値が無いとき**: `Context::getProperty` は `findValue` が値を返さなければ `WasmResult::NotFound`。
- **各属性**（`source/extensions/filters/common/expr/context.cc`）:
  - `request.url_path`: `:path` の最初の `?` より前（`UrlPath`）。`request.path` はクエリを含む。`request.query` は `?` の後（無ければ空の文字列）。
  - `request.time`: `StreamInfo::startTime()`（attributes.rst は「Time of the first byte received」、型は timestamp）。
  - `request.size`: `Content-Length`（読めなければ値無し）、無ければ受けたバイト数。`request.total_size`: 受けたバイト数と要求ヘッダの
    `byteSize()` の和。どちらも int。
  - `response.code`: `responseCode()` が無ければ値を返さない（→ NotFound）。int。`response.code_details`: `responseCodeDetails()`
    （無ければ値無し）。
  - `source.address`・`destination.address` は接続の両端のアドレス（`アドレス:ポート`）、`source.port` 等は int、`connection.id` は uint。
- **ローカル応答**（2026-11-30 の計画でタグ v1.36.0 を読んだ。今回は読み直していない）:
  - `source/common/http/filter_manager.cc` の `DownstreamFilterManager::sendLocalReply` は 3 つに分かれる。応答ヘッダがまだ無ければ
    `sendLocalReplyViaFilterChain` で先頭の encoder から全部通す。応答ヘッダの段が始まった後でまだ送っていなければ
    `sendDirectLocalReply`（フィルタを通さない）。送った後ならストリームをリセットする。v1.34.0 も同じ。
  - Wasm の `Context::sendLocalResponse` は VM の呼び出しの後に `sendLocalReply` を呼ぶ。`encodeHeaders` は context を作っていない
    フィルタ（`!in_vm_context_created_`）と、失敗した VM の 503 を送ったフィルタ（`failure_local_reply_sent_`。v1.34.0 には無い）を
    飛ばす。つまり、要求の段を走らせたフィルタは、ローカル応答を送った本人も含めて応答の段が呼ばれる。
  - `source/common/router/router.cc` の direct_response・経路の無い 404・健全な上流の無い 503 も `sendLocalReply` を呼ぶ。
- **SDK の読み方**:
  - Rust の SDK（crates.io の `proxy-wasm` 0.2.5 の `src/hostcalls.rs` の `get_property`）は `Option<Bytes>` を返すだけで、解釈は
    フィルタのコード。NotFound は `None`。パスは要素を NUL で区切る（`serialize_property_path`）。
  - Go の SDK（tetratelabs/proxy-wasm-go-sdk v0.24.0 の `properties` パッケージ）は `GetRequestTime`・`GetResponseCode`・
    `GetRequestSize`・`GetRequestTotalSize` を `binary.LittleEndian.Uint64` で読み、長さを確かめない（`serialization.go` の
    `deserializeUint64`・`deserializeTimestamp`）。veil の以前の `"200"`（3 バイト）では範囲外のアクセスで panic し得た（推測。
    Go の標準の動き）。

### 起票のときの読み（Gemini）との違い

- 「Rust の SDK のフィルタは 8 バイトを `i64::from_le_bytes` で読む」: Rust の SDK は解釈しない（フィルタのコードが読む）。解釈の関数を
  持つのは Go の SDK。
- 候補 3 は形だけでは足りない: 値の無い `response.code` は NotFound（veil は 0 を返していた）。`request.total_size` は意味も違う
  （Envoy は受けたバイト数とヘッダの大きさの和、veil は要求の本文の長さ）。
- 候補 1 で確かめる対象は、フィルタ自身の `send_local_response` だけでは足りない: `Respond`（Envoy の direct_response）・経路の無い 404・
  上流の 502・503 も Envoy では応答の段を通る。veil はどれも通さない。

## 決めたこと（利用者、2026-12-06。計画の推奨のとおり）

- D2 = (a): int・uint は 8 バイトのリトルエンディアン。`request.time` は要求の開始時刻の Unix ナノ秒の i64（LE）。値の無い
  `response.code` は NotFound（`"0"` にしない）。
- D3 = (a): 各プロトコルが持っている要求の開始時刻の `Instant` を `RequestInfo` に入れ、読むときに壁時計へ直す（飽和させ、壁時計が
  戻っても panic しない）。要求ごとの時刻の読み取り・syscall を足さない。
- D4 = (a): `request.url_path` からクエリを除くことと `response.code` の NotFound はここで直す。ほかの違いはガイドの互換の表に書き、
  別のチケットにする（下の「残り」）。
- D1（段階 B）: 未定。

## 段階 A で変えたこと（2026-12-06）

- `src/wasm/host/properties.rs`: `PropertyValue` に 8 バイトをその場で持つ `Num([u8; 8])` と、共有の文字列の先頭を返す
  `StrPrefix(Arc<str>, usize)` を足した。
  - `request.time` → 要求の開始時刻の Unix ナノ秒の i64 LE（`unix_nanos_before`: 経過を先に測ってから壁時計を読み、エポックより前は 0・
    i64 に収まらなければ `i64::MAX`）。要求の属性の無い context（メッシュのデータプレーン・L4）は読んだ時刻。
  - `request.total_size` → u64 LE（値の意味は本文の長さのまま）。
  - `response.code` → 応答のステータスの u64 LE。0（応答の前）なら NotFound。
  - `request.url_path` → クエリ文字列を除いたパス（`request.path` は今までどおりクエリを含む）。
  - 読むたびの `to_string` の確保（3 つ）が消えた。`url_path` も複製しない。
- `src/wasm/context.rs`: `RequestInfo` に `start: Instant` を足した。
- 開始時刻を入れる所（要求ごとに足したのは、既にある構造体への `Instant` 1 つの書き込みだけ。Wasm のモジュールの無いルートは通らない）:
  - HTTP/2（`src/proxy/h2.rs` の `h2_dispatch`）: `ctx.start`（`logging::request_start_instant()`。アクセスログ・メトリクスが無効なら
    `coarse_now`）。
  - HTTP/3（`src/http3_server/request_task.rs` の `handle_request_impl`）: `start_time`（同じ）。
  - HTTP/1.1（`src/proxy/h1.rs`）と拡張 CONNECT のトンネル（`src/proxy/ws_tunnel.rs`）: `runtime::time::coarse_now()`（HTTP/1.1 の
    アクセスログの開始時刻は Wasm の段の後に分岐ごとに取るので使えない）。
- 時刻の粗さ: `coarse_now()` は実行器が周回の始まり（io_uring は `submit_and_wait` から起きた後と、タイマーがあれば周回ごと。reactor は
  poller から戻った後）に読んだ時刻（`src/runtime/uring/timer.rs`・`src/runtime/reactor/timer.rs`）。要求の頭を読み終えた周回の
  始まりの時刻なので、その周回の処理の分だけ実際より早い（ふつうはマイクロ秒〜1 ミリ秒未満。重い周回ではそれ以上）。また HTTP/2・
  HTTP/3 は Wasm のルートでは本文を全部受けてから要求のタスクを始めるので、開始時刻は本文の後になる。Envoy の「最初のバイト」とは
  違う（ガイドに書き、[B-563](../bugs/B-563-wasm-request-time-and-total-size-differ-from-envoy.md) に分けた）。
- `src/wasm/host/properties.rs`・`tests/proxy_wasm_conformance.rs` に試験を足した（下）。
- ガイド（英日）: `wasm.md` に「Property Values」（「プロパティの値」）の節を作り、全プロパティの型・形・Envoy との違い・無い属性・
  Rust での読み方と、10 進の文字列として読んでいたフィルタの移行を書いた。`allowed_properties` の行はその節を指す。Filter Phases の後に
  ローカル応答が応答の段を通らない違いを書いた。`on_log` の `response.code` は「0」から「無い」へ。`migration-envoy.md` の
  `envoy.filters.http.wasm` の行に残る違い（疑似ヘッダの書き換え・プロパティ・`on_log` のステータス・ローカル応答と応答の段）を書き、
  HTTP フィルタの表の `wasm` を `=` から `≈` にした。`examples/config.toml` は形式を書いていないので変えていない。
- [F-339](F-339-v0120-user-docs-review.md) の「v0.12.0 のリリースノートへ渡すもの」に、破壊的な変更として移行の手順と一緒に足した。

repo の中に、変えたプロパティを 10 進として読むフィルタ・試験は無い（`examples/wasm-filters/*/src` の `get_property` は `request.path`・
`plugin_data`・`source.address` だけ。`tests/` の WAT は `request.path`・`request.method`・`source.address` だけ）。

## 候補ごとの扱い

| 違い | 扱い |
|---|---|
| ローカル応答・`Respond`・veil のエラー応答が応答の段を通らない（候補 1） | 段階 B（D1 の判断待ち）。それまではガイド（英日）の Filter Phases の後と `migration-envoy.md` に違いとして書いた |
| `request.time` の形・単位・意味（候補 2） | 直した（要求の開始時刻の Unix ナノ秒の i64 LE） |
| `request.time` の起点（Envoy は最初のバイト、veil は扱い始め。HTTP/2・HTTP/3 は本文の後） | ガイドに書き、B-563 |
| 数値の形（候補 3） | 直した（`request.total_size`・`response.code` を 8 バイト LE） |
| 値の無い `response.code` が 0 | 直した（NotFound） |
| `request.url_path` がクエリを含む | 直した（D4） |
| `request.total_size` の意味（本文の長さ） | ガイドに書き、B-563 |
| `source.address` にポートが無い・`destination.address` が固定の `0.0.0.0:0` | ガイドに書き、[B-562](../bugs/B-562-wasm-source-destination-address-differ-from-envoy.md) |
| `response.code_details` が固定の `via veil-proxy` | ガイドに書き、[B-564](../bugs/B-564-wasm-response-code-details-fixed.md) |
| Envoy の属性で veil に無いもの（`request.size`・`request.duration`・`source.port`・`connection.id`・`response.size` 等） | ガイドに書き、[F-347](F-347-wasm-envoy-attributes-missing.md) |
| `response.code` が応答ヘッダの段にしか無い（応答本文・トレーラの段・`on_log` で無い）、`source.address` が応答の段・`on_log` で空 | ガイドに書いた。段の間で context を空にするため（`release_session` の `recycle`）。`on_log` は [F-336](F-336-wasm-on-log-response-values.md)。F-336 の第 1 段（ステータス・クライアントのアドレスを要求の並びに持つ）で応答本文の段も一緒に扱う（F-336 に書き足した） |

## 試験

- 単体（`src/wasm/host/properties.rs`）:
  - `f338_numbers_are_8_byte_le_and_need_permission`: 3 つのプロパティが `Num` で、`*`・`request.*`/`response.*`・パスそのものの許可で
    読め、許していなければ値があっても読めない。応答の前の `response.code` は無い。
  - `f338_request_time_is_the_request_start_and_saturates`: 要求の属性が無ければ読んだ時刻、10 秒前に始まった要求は 10 秒前、開始時刻が
    先でも panic しない。`unix_nanos_before` はエポックより前・経過が長すぎる・i64 に収まらないときに飽和する。
  - `f338_url_path_has_no_query`: クエリを除き、共有の文字列を複製しない。
- 適合（`tests/proxy_wasm_conformance.rs`。`abi_harness.wat` の `test_proxy_get_property` を NUL 区切りのパスで呼ぶ）:
  - `f338_number_properties_are_8_byte_little_endian`: `request.total_size`・`response.code` が 8 バイト LE、応答の前の `response.code` が
    NotFound、`request.time` が 8 バイト。
  - `f338_request_url_path_has_no_query`。
  - `f338_request_time_is_the_request_start`: 10 秒前に始まった要求の `request.time` が 10 秒前（±1 秒）で、2 回読んでも同じ。
- 修正の前（9fa7b420）の結果は「検証」。

## 検証

aofish の WSL（16 CPU）の作業用の clone で、9fa7b420 に段階 A の差分を当てて回した（2026-12-06〜07。cargo は `/tmp/vp-bench.lock` の下）。

| 項目 | 結果 |
|---|---|
| `cargo fmt --all -- --check` | 成功 |
| `cargo clippy --all-targets --features full -- -D warnings` | 成功（警告 0） |
| `cargo clippy --all-targets --features full,epoll -- -D warnings` | 成功（警告 0） |
| `cargo check --no-default-features`・`--no-default-features --features http2`・`--no-default-features --features wasm`・`--no-default-features --features wasm,http3`・`--features wasm`・`--features full,handler` | すべて成功 |
| `cargo test --lib --features full` | 1590 件成功（F-338 の単体 3 件を含む） |
| `cargo test --test proxy_wasm_conformance --features full` | 23 件成功（F-338 の 3 件を含む） |
| `cargo test --test f148_wasm_plugin_config --features full` | 3 件成功 |
| `cargo test --test integration_tests --features full` | 63 件成功 |
| `cargo test --test standalone_e2e --features full` | 113 件成功 |
| `cargo test --test standalone_e2e --features full,epoll` | 113 件成功 |
| `tools/lint/check-messages.py`・`tools/lint/check-user-docs.py` | 成功 |

修正の前（9fa7b420 に適合試験だけを足したもの）:

| 試験 | 9fa7b420 | 段階 A |
|---|---|---|
| 適合 `f338_number_properties_are_8_byte_little_endian` | 失敗（`request.total_size` が 10 進の文字列 `"5"`。最初の assert で止まる） | 成功 |
| 適合 `f338_request_url_path_has_no_query` | 失敗（`request.url_path` が `/api/items?id=7`） | 成功 |
| 適合 `f338_request_time_is_the_request_start` | コンパイルできない（`RequestInfo::start` が無い） | 成功 |
| 単体 3 件（`src/wasm/host/properties.rs`） | コンパイルできない（`PropertyValue::Num`・`StrPrefix`・`unix_nanos_before` が無い） | 成功 |

回していないもの: Windows（`full-windows`）・macOS・BSD の clippy と試験（aofish の WSL の rustup のターゲットは `x86_64-unknown-linux-gnu` だけ。触ったファイルに
`cfg(unix)` 等の分岐は無く、`coarse_now` は reactor にもある）、`tests/e2e_setup.sh` の E2E、性能の A/B（要求ごとに足したのは既にある
構造体への `Instant` 1 つの書き込みだけで、Wasm のルートだけ）。

## 残り

- 段階 B（D1）: ローカル応答（フィルタの `send_local_response`・`Respond`・veil のエラー応答）を Wasm の応答の段に通す。計画は
  `docs/artifacts/v0120-backlog/plan/plan-detail.md` の F-338 の節（F-336 第 1 段のローカル応答のログの関数の前に足す）。
- B-562・B-563・B-564・F-347（D4 で分けたもの）。
- メッシュ（Istio の WasmPlugin）の Wasm は `on_log` を呼ばない（F-336 の範囲外の別件。計画の D5）。

## 出典

- Envoy v1.36.0: <https://github.com/envoyproxy/envoy/blob/v1.36.0/docs/root/intro/arch_overview/advanced/attributes.rst>・
  <https://github.com/envoyproxy/envoy/blob/v1.36.0/source/extensions/common/wasm/context.cc>・
  <https://github.com/envoyproxy/envoy/blob/v1.36.0/source/extensions/filters/common/expr/context.cc>・
  <https://github.com/envoyproxy/envoy/blob/v1.36.0/source/common/http/filter_manager.cc>・
  <https://github.com/envoyproxy/envoy/blob/v1.36.0/source/common/router/router.cc>
- 比べた Envoy v1.34.0: <https://github.com/envoyproxy/envoy/blob/v1.34.0/source/extensions/common/wasm/context.cc>・
  <https://github.com/envoyproxy/envoy/blob/v1.34.0/source/common/http/filter_manager.cc>
- Rust の SDK: crates.io の `proxy-wasm` 0.2.5（`src/hostcalls.rs` の `get_property`・`serialize_property_path`、`src/traits.rs` の `get_property`）
- Go の SDK v0.24.0: <https://github.com/tetratelabs/proxy-wasm-go-sdk/blob/v0.24.0/properties/request.go>・
  <https://github.com/tetratelabs/proxy-wasm-go-sdk/blob/v0.24.0/properties/response.go>・
  <https://github.com/tetratelabs/proxy-wasm-go-sdk/blob/v0.24.0/properties/util.go>・
  <https://github.com/tetratelabs/proxy-wasm-go-sdk/blob/v0.24.0/properties/serialization.go>
- 起票のときの Gemini の読み: `docs/artifacts/proxy-wasm-perf/gemini/ans-12-review-b504-fix.md` の 5

## 関連

- [F-327](F-327-proxy-wasm-path-cost.md)（調査で見つけた）・[F-336](F-336-wasm-on-log-response-values.md)（`proxy_on_log` で見える値）・
  [F-329](F-329-wasm-single-fiber-entry-per-request.md)（1 回の出入りの段）・B-300（応答ヘッダの段のローカル応答）・B-408（疑似ヘッダと
  要求の属性）・[B-562](../bugs/B-562-wasm-source-destination-address-differ-from-envoy.md)・
  [B-563](../bugs/B-563-wasm-request-time-and-total-size-differ-from-envoy.md)・[B-564](../bugs/B-564-wasm-response-code-details-fixed.md)・
  [F-347](F-347-wasm-envoy-attributes-missing.md)
