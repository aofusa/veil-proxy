# B-745: Proxy-Wasm のローカル応答のヘッダの値の前後の空白と、CR・LF・NUL 以外の制御文字を確かめない

**状態: 修正済み（2026-12-21、未リリース。B-724 の見直し〈第 7 段のレビュー〉で見つけた。v0.11.0 まで同じ）**

## 事象

`local_response_headers`（`src/wasm/host/stream.rs`）は値の CR・LF・NUL だけを確かめていた（B-724 は名前だけを直し、値は
「この件では変えない」とした）。

- 前後に SP・HTAB のある値（`x-pad: " v "`）: HTTP/2・HTTP/3 では malformed（RFC 9113 §8.2.1・RFC 9114 §4.2）。クライアントは
  ストリームを誤りにする。HTTP/1.1 は値の一部として書いた（受け手は前後の空白を除くので見えない）。
- HTAB 以外の制御文字（0x01〜0x08・0x0b〜0x0c・0x0e〜0x1f・0x7f）: RFC 9110 §5.5 の field-value に無い。HTTP/1.1 にそのまま
  書き、HTTP/2・HTTP/3 にも載せた（受け手によって拒否・切り詰め）。要求の側ではすでに拒否している（[B-233](B-233-h2-h3-c0-control-chars-and-text-log-escaping.md) の
  `http_utils::is_valid_h2_field_value`）。

## 修正

決め（第 8 段の指示）: ホストが値の前後の SP・HTAB を除き（スライスで切るだけ。確保しない）、HTAB 以外の制御文字
（0x00〜0x08・0x0a〜0x1f・0x7f）を含む組は捨てる。

- `local_response_headers` は `trim_sp_htab` で切った値を名前の検査（`is_writable_h1_field`）と `has_ctl` に通し、通った組だけを
  取る。`is_valid_h2_field_value` は `http2`・`http3` の feature のときだけあるので使わず、同じ規則の小さい関数を置いた。
- メッシュ・メッシュでない経路（HTTP/1.1・HTTP/2・HTTP/3）とも同じ取り出しを通る。

要求の経路の費用: ローカル応答を作るとき（ホストの呼び出し）の値の 1 回の走査だけ。

## 試験

- `wasm::host::stream::local_response_tests::local_response_values_are_trimmed_and_control_characters_dropped`（ホストの単体）。
- `mesh::{http1,h2}::tests::plugin_reply_framing_and_connection_fields`: `x-pad: " \t v \t"` は `v` で、`x-ctl: "a\x01b"` は届かない
  （HTTP/1.1 の試験の読み手は値の前後を除かないので、書いたバイト列を見ている）。
- 自己完結型 E2E の `wasm_attribute_tests::b724_b725_plugin_reply_fields_and_status_on_{http1,h2c,http2,http3}`（`/a/lv`）: `x-pad` は
  `v`、中の HTAB は残る（`x-in: a\tb`）、`x-ctl`（0x01）・`x-del`（0x7f）は届かない。HTTP/1.1 は書いたバイト列も見る。

## 確かめ

第 8 段の共通の検査（[B-723](B-723-mesh-h2-upstream-no-body-responses-sent-chunked.md) の「第 8 段」）。

## 関連

- [B-724](B-724-wasm-local-response-header-names-not-checked.md)（名前）・[B-736](B-736-wasm-local-reply-framing-headers.md)（枠付け）
- [B-746](B-746-wasm-forwarded-header-map-framing.md)（転送する要求・応答のヘッダの表の値も同じく確かめない）
- [F-339](../features/F-339-v0120-user-docs-review.md) のリリースノートへ渡す表（動きの変更）
