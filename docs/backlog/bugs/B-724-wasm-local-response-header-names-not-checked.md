# B-724: Proxy-Wasm のローカル応答のヘッダの名前を確かめず、`content-length `・`:status`・`x:y` をそのまま書く

**状態: 修正済み（2026-12-21、未リリース。B-701 の見直し〈第 6 段のレビュー〉で見つけた。v0.10.1 から v0.11.0 まで同じ）**

## 事象

`proxy_send_local_response` のヘッダ（直列化した表）は `src/wasm/host/stream.rs` の `local_response_headers` が取り出す。
v0.10.1 からの取り出しは、名前が空のものと、名前か値に CR・LF・NUL を含むものだけを捨て、名前を小文字にした。名前が token
（RFC 9110 §5.6.2）でないものは通った:

- 後ろに空白のある `content-length `、`:` を含む `x:y`、空白を含む `a b`、ASCII でない名前。
- 疑似ヘッダ（`:status`・`:path` 等）。

書き手は名前の合うもの（`content-length`・`connection` 等）だけを自分の値に置き換えるので、こうした名前はそのまま出た:

- HTTP/1.1（メッシュの `complete_local`、メッシュでない経路の `write_wasm_local_head_h1`）: `content-length : 3` の行を書き手の
  `content-length` の隣に書く（受け手によっては 2 つ目の長さとして読み、応答の区切りが食い違う）。`x:y: 1` は名前 `x` の
  ヘッダに、`:status: 200` は名前の無い行になる。
- HTTP/2・HTTP/3: 通常のヘッダの後ろに疑似ヘッダを置き、名前に空白や大文字でない不正な文字を持つ HEADERS（RFC 9113 §8.2・
  §8.3 の malformed）を送る。クライアントはストリームのエラーにする。

v0.10.0 までは取り出しで何も捨てていなかった（v0.10.1 の B-266〜B-283 の作業で CR・LF・NUL を捨てるようにした）。

## 影響

フィルタの作者が決める値なので、外の要求の送り手が直接作れるものではない。ただし要求の値（パス・ヘッダ）をローカル応答のヘッダの
名前に写すフィルタなら、送り手が名前を決められる（`content-length ` のような名前で応答の区切りを食い違わせられる）。例のフィルタ
（`examples/wasm-filters/`）が使う名前（`content-type`・`www-authenticate`・`x-waf-block`・`x-waf-category`・`x-configure-count`・
`x-instance-seq`・`x-wasm-trailer-reject`・`X-Wasm-Http-Call-Status`・`X-Wasm-Http-Call`）は token で、変わらない。cache-filter は
設定の名前で上流の応答ヘッダを写して返す（`:status` 等を設定すれば、以前は書かれ、今は捨てる）。

## 修正

`local_response_headers` は、ヘッダの表に書くときの検査（`headers.rs` の `guest_field_ok`）と同じ規則で、疑似ヘッダは許さない
もの（`http_utils::is_writable_h1_field`: 名前が token で空でない・値に CR・LF・NUL が無い）を通った組だけを取る。名前は今までどおり
小文字にする。表が壊れていれば今までどおりヘッダ無し。メッシュでもメッシュでない経路（HTTP/1.1・HTTP/2・HTTP/3）でも同じ
取り出しを通る。値は、この件では CR・LF・NUL だけを確かめた。前後の空白（HTTP/2・HTTP/3 では malformed）と HTAB 以外の制御文字は
第 8 段の [B-745](B-745-wasm-local-reply-header-values.md) で直した（前後の SP・HTAB を除き、制御文字のある組は捨てる）。枠付けと
接続のヘッダは [B-736](B-736-wasm-local-reply-framing-headers.md) で捨てる。

## 試験

- `wasm::host::stream::local_response_tests::local_response_headers_keep_only_field_names`（ホストの単体）: `content-length `・
  ` content-type`・`x:y`・`:status`・`:path`・`a b`・ASCII でない名前・タブを含む名前を捨て、token の名前（記号を含む）・
  `www-authenticate` の値・空の値は残す。`local_response_headers_are_lowercased_and_injection_free` は、ASCII でない名前の組を
  捨てるように直した（値の ASCII でないバイトは残る）。
- `mesh::http1::tests::plugin_reply_drops_headers_that_are_not_fields`・`mesh::h2::tests::plugin_reply_drops_headers_that_are_not_fields`:
  メッシュのプラグインのローカル応答（`mesh::wasm::fixture::BAD_HEADER_REPLY`）。HTTP/1.1 はキープアライブで 2 回。
- 自己完結型 E2E の `wasm_attribute_tests::b724_b725_plugin_reply_fields_and_status_on_{http1,h2c,http2,http3}`: メッシュでない
  経路の同じ応答（`/a/lh`）。

## 確かめ

aofish（WSL2・glibc）で 2026-12-21 に回した。木（作業用のパッチ md5 `08b9c7034b17072cbbf49587e128771e`）・共通の検査
（fmt・clippy の 3 つの組・新しい試験の 20 回・GitHub）は [B-723](B-723-mesh-h2-upstream-no-body-responses-sent-chunked.md) の確かめ。

- 直した形を環境変数で直す前の形（名前が空のものと CR・LF・NUL を含むものだけを捨てる）に戻せる同じビルドの変異（`R7_B724`。
  `full,mesh-istio,mesh-linkerd`）: 3 件落ちる。
  - `wasm::host::stream::local_response_tests::local_response_headers_keep_only_field_names`: `content-length `・` content-type`・
    `x:y`・`:status`・`:path`・`a b`・ASCII でない名前・タブを含む名前が残る。
  - `mesh::http1::tests::plugin_reply_drops_headers_that_are_not_fields`: 応答に `content-length `・`x:y` が書かれる
    （書き手が `content-length: 18` も付けるので長さの行が 2 つになる）。
  - `mesh::h2::tests::plugin_reply_drops_headers_that_are_not_fields`: 応答のストリームがリセットされる。
  - ほかの新しい試験 11 件は通る。変異なしの同じビルドでは 3 件とも通る。
- 自己完結型 E2E の `wasm_attribute_tests::b724_b725_plugin_reply_fields_and_status_on_{http1,h2c,http2,http3}`（メッシュでない
  経路。`/a/lh`）: `full`・`full,epoll` とも 20 回とも通る。GitHub の ci の自己完結型 E2E（両方のバックエンド）でも通った。
- 例のフィルタ（`examples/wasm-filters/`）は影響を受けない（2026-12-21 に読んで確かめた）: ローカル応答のヘッダの名前はどれも
  token（`content-type`・`x-waf-block`・`www-authenticate`・`X-Wasm-Http-Call-Status` 等。大文字は小文字になる）、ステータスは
  200〜599（403・401・500・200、cache-filter の 304 とキャッシュした応答のステータス）。lua-filter の `send_local_response` は
  スクリプトが選ぶステータスをそのまま渡す（1xx は B-725 で 500 になる）。

## 関連

- [B-725](B-725-local-reply-1xx-final-status.md)（同じ関数の、ステータスの範囲）
- [B-701](B-701-mesh-local-reply-body-on-head-and-204.md)
