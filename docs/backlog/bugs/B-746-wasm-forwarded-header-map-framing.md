# B-746: Proxy-Wasm のフィルタがヘッダの表の操作で、転送する要求・応答の枠付けと接続のヘッダ（`content-length` 等）と前後に空白・制御文字のある値を置ける

**状態: 未着手（2026-12-21、B-736 の第 8 段で隣の経路を確かめて見つけた。コードの読み。直すのは B-736 の 1 行の流用では済まないので
第 8 段では直さない）**

## 事象

フィルタはヘッダの表（`proxy_add_header_map_value`・`proxy_replace_header_map_value`・`proxy_remove_header_map_value`・
`proxy_set_header_map_pairs`）で、転送する要求（要求ヘッダの段）と応答（応答ヘッダの段）のヘッダを書き換えられる。ホストの検査
（`src/wasm/host/headers.rs` の 90 行目の `guest_field_ok`）は名前が token・値に CR・LF・NUL が無いことだけを見る。B-736・B-745 が
ローカル応答に入れた規則（枠付けと接続のヘッダは書き手が決める・値の前後の空白を除く・HTAB 以外の制御文字を拒む）は、転送の
経路には無い。経路ごとに読んだ結果（cdee8cfb + 第 8 段の木）:

| 経路 | フィルタが置いた枠付けのヘッダ | 結果 |
|---|---|---|
| メッシュでない HTTP/1.1 → HTTP/1.1 の上流の要求（要求ヘッダの段だけのモジュール。`src/proxy/h1.rs` の 1323 行目の `Continue` の枝） | `content-length` は残る（`src/proxy/forward.rs` の 1590 行目は chunked のときだけ捨てる）。本文はクライアントの元の区切り（`content_length`・`is_chunked`）で送る。`transfer-encoding` 等のホップバイホップは捨てる | **上流への要求の区切りが食い違う**: 替えた・2 つ目の `content-length` の後ろで、本文の残りがプールした上流の接続の次の要求として読まれる（要求の密輸の形）。本文の段を走らせたときは `set_body_framing_headers` が決め直すので起きない |
| メッシュの HTTP/1.1 → HTTP/1.1 の上流の要求（`src/mesh/l7.rs` の 1074 行目の `upstream_request_headers`） | `content-length` は残る。クライアントが chunked なら `transfer-encoding` はフィルタの値のまま渡す（消せば渡さない）。本文は `scan_request_headers` の区切りで送る | 同じく上流への要求の区切りが食い違う（chunked の本文を `transfer-encoding` 無しで送る形も） |
| メッシュの HTTP/1.1 のクライアントへの中継の応答（`src/mesh/http1.rs` の `forward` の 1287〜1305 行目） | `content-length` は本文の無い応答（`empty`）のときだけ捨てる。上流が chunked なら `transfer-encoding` も書く。本文は上流の区切り（`rh.framing`）で送る | **クライアントへの応答の区切りが食い違う**（キープアライブの接続の応答の列がずれる。chunked の応答に `content-length` を足せば CL と TE の両方） |
| メッシュでない HTTP/1.1 のクライアントへの中継の応答（`src/proxy/sendfile.rs` の 1002 行目の `is_framing`） | `content-length`・`transfer-encoding`・`connection` はフィルタのものを捨てて元の行を戻す | 区切りは守られる。`keep-alive`・`proxy-connection`・`upgrade`・`te`・`trailer` はフィルタの値のまま書く（区切りは変わらない） |
| HTTP/2 のクライアントへの中継の応答（`src/proxy/h2.rs` の 1920 行目の `h2_finish_upstream_headers`、メッシュの `src/mesh/h2.rs` の 822・1216 行目） | 上流の接続ごとのヘッダはフィルタの前に捨てるが、フィルタが置いたものは HEADERS に載る（`http2/connection.rs` の `send_headers_internal` は名前を見ない）。`content-length` もフィルタの値 | malformed な応答（RFC 9113 §8.2.2・§8.1.1）。クライアントはストリームを誤りにする |
| HTTP/3 のクライアントへの中継の応答（`src/http3_server/request_task.rs` の 1928・2427 行目） | HTTP/2 と同じ | malformed な応答（RFC 9114 §4.2） |
| HTTP/3 → 上流の要求（`request_task.rs` の 1663 行目） | `connection`・`keep-alive`・`transfer-encoding` は捨てる。`content-length`・`upgrade`・`te` 等は残る | 上流の種類と本文の送り方による（未確かめ） |

値: どの経路でも、前後に SP・HTAB のある値と HTAB 以外の制御文字（CR・LF・NUL を除く）を含む値をフィルタが置ける。HTTP/2・HTTP/3
のクライアントへは malformed、HTTP/1.1 へはそのまま書く（要求の側の B-233 と食い違う）。

## 影響

フィルタの作者が決める値。要求や上流の値を写すフィルタなら、要求の送り手が `content-length` を決められる。上流への要求の区切りの
食い違いは、プールした上流の接続を使う経路で要求の密輸の形になる（B-318 と同じ種類: ホストの検査が要求の分割を防ぐのと同じ理由で、
区切りも書き手が決めるべき）。

## 直し方の案（未着手）

- 枠付けは書き手が決める: 転送の書き手は、フィルタの後のヘッダの `content-length`・`transfer-encoding` を捨て、送る本文の区切り
  （要求: クライアントの元の区切りか本文の段の結果、応答: 上流の区切り）から書き直す。メッシュでない HTTP/1.1 の応答の
  `is_framing` と同じ形を、上流への要求（`write_upstream_request_headers` の呼び出し側）・メッシュの 2 つの書き手・HTTP/2・HTTP/3 の
  中継へ。ホップバイホップ（`keep-alive`・`proxy-connection`・`upgrade`・`te`・`trailer`・`connection`）もフィルタの後で捨てる。
  費用はモジュールのあるルートだけ（フィルタの後の 1 回の走査）。
- 値: `guest_field_ok` に HTAB 以外の制御文字の拒否を足し（ホストの呼び出しで BadArgument）、前後の空白は書き手で除くか拒む
  （Envoy は前後の空白を除く）。値を替えるので、フィルタの API の振る舞いの判断が要る。

## 関連

- [B-736](B-736-wasm-local-reply-framing-headers.md)・[B-745](B-745-wasm-local-reply-header-values.md)（ローカル応答の同じ規則）
- [B-318](B-318-header-and-log-injection.md)（ヘッダの表の CR・LF・NUL）・[B-233](B-233-h2-h3-c0-control-chars-and-text-log-escaping.md)
  （要求の制御文字）
