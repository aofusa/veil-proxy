# B-1056: メッシュ: 身元のヘッダの `_` の別名が消されない

**状態: 完了（2026-12-29。2026-12-24 起票）**。優先度 P2（安全性。B-1051 と同じ種類。B-1032 の S30 と同じ場所）。

- 場所・領域: メッシュ

## 事実

メッシュ: veil が消して付け直す身元のヘッダ（`x-forwarded-client-cert`・`l5d-client-id`。`src/mesh/l7.rs:1087`・`1099`）の `_` の別名（`x_forwarded_client_cert` など）は、消されずに上流へ届く。`-` を `_` に直して変数にするアプリ（CGI・WSGI の形）では、偽の身元が、本物と同じ変数で読まれ得る（mTLS でない要求では、偽の値だけが在る）。直し = B-1051 の比較を使って消す（身元のヘッダを扱う道だけの費用）。各アプリのサーバの `_` の扱いは未確認。出どころ = B-1020 の見直しの直す 1 の末尾

- 2026-12-25: （B-1022 の見直しの起票の案 1）段 0 のゲートウェイで捨てる・置き換える転送ヘッダ（`x-forwarded-proto`・`x-real-ip`・`forwarded`・`x-envoy-external-address`・`x-envoy-internal`）も、名前を `==` で比べる = `x_forwarded_proto: https`・`x_real_ip` は消えずに届く。B-1051 の `same_variable` で比べる

## 原因

消す・付け直す名前を `eq_ignore_ascii_case` で比べていた（区切りの字だけが違う名前は別の名前になる）。

## 直し

`same_variable`（`src/mesh/jwt.rs`。`pub(super)` で共有）で比べて別名も捨てる。値を読むのは、大小文字だけが違う本物の名前から
だけ。

- 手前にプロキシの無い受け口（`replace_forwarding_headers`）: `x-forwarded-proto`・`x-real-ip`・`forwarded`・
  `x-envoy-external-address`・`x-envoy-internal`。
- 上流へ送る時（`upstream_request_headers`。HTTP/1.1・HTTP/2・ミラー）: `x-forwarded-client-cert`・`x-envoy-peer-metadata`・
  `x-envoy-peer-metadata-id`・`x-envoy-attempt-count`・`l5d-client-id`・`l5d-orig-proto`（Linkerd）。
  転送のヘッダ（`ALIASES_REMOVED_HEADERS`: `x-forwarded-for`・`x-forwarded-proto`・`x-real-ip`・`x-envoy-external-address`・
  `x-envoy-internal`）の別名は、受け口の種類・`numTrustedProxies`・Linkerd に依らず消す（本物の名前の扱いは変えない）。
- JWT の出力ヘッダに、後の 4 つ（`x-forwarded-proto` 以下）の別名を書いた設定は断る（検証した値がここで消えるため）。
- 応答のヘッダ・ルートの照合・認可の条件のヘッダ名の比べ方は変えていない。

## 試験と確かめ

単体 `b1056_`（`src/mesh/l7.rs` 6 本・`src/mesh/jwt.rs` 1 本）。直す前は 3 本が赤（probe 52456416631）、別名の値を本物として読む変異でも 3 本が赤
（52457384148）。直した後は `repeat=20`（io_uring 52458543733・epoll 52457096928）、lib の全部（52457101247）、
`mesh_istio_fixtures`（52457797198）、clippy 3 組（52456603791・52458138121・52458142312）、doc（52458548568）が緑。
各アプリのサーバの `_` の扱いと、kind の E2E は確かめていない。
