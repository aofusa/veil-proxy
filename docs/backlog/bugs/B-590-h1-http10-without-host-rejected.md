# B-590: Host の無い HTTP/1.0 の要求が 400 になる（Host が必須なのは HTTP/1.1 だけ）。HTTP/1.0 は接続を続けない

**状態: 修正済み（2026-12-08、fix/v0120-b590-h1-small）**

（2026-12-08 に B-557・B-579 の作業の続きで、コードを読んで見つけた報告。読みと自己完結型 E2E で確かめた）

## 事象

- `src/proxy/h1.rs` は `validate_host_header(&headers_for_proxy, 1)` を常に副バージョン 1 で呼ぶので、`Host` の無い
  HTTP/1.0 の要求（`GET / HTTP/1.0`。Host を付けないヘルスチェッカーがある）が 400 になる。RFC 9112 §3.2 が `Host` を必須とするのは
  HTTP/1.1 だけで、`validate_host_header` 自体は副バージョンが 0 なら通す。
- 直す前に HTTP/1.0 の経路を読むと、`Host` のある HTTP/1.0 の要求も次の扱いになっていた（今まで試験が無かった）。
  `Connection: close` が無ければ接続を続ける（`client_wants_close` は `Connection: close` だけを見る）。応答は
  `Connection: keep-alive` 付きで返る。HTTP/1.0 のクライアントは `Connection: keep-alive` を送らなければ応答の後の接続の終わりを
  待つので、`Host` を外すだけを直すと、ヘルスチェッカーは応答を受けた後で接続が閉じるのを待ち続ける（アイドルタイムアウトまで）。

## 原因

`validate_host_header` の副バージョンの引数に、解析した要求の版（`http10`。`parse_request_head` が `httparse` の `version == Some(0)` から
立てる）を渡していなかった。接続を続けるかの判断も HTTP/1.0 の既定（閉じる）を見ていなかった。

## 修正

`src/proxy/h1.rs`:

- `validate_host_header` に実際の副バージョン（`u8::from(!http10)`）を渡す。`Host` の無い HTTP/1.0 の要求は空のホスト
  （`host_bytes` は空）で経路を選ぶ。`host` 条件のあるルートには当たらず、無いルートに当たる。
- `client_wants_close` に「HTTP/1.0 で `Connection: keep-alive` が無い」を足す（RFC 9112 付録 C.2.2）。閉じる経路（`Connection: close`
  を付けて応答の後に閉じる）は既存のもの。`Connection: keep-alive` を付けた HTTP/1.0 は今までどおり続ける。

## 確認

`tests/standalone/route_preview_tests.rs` の `b590_h1_http10_without_host_is_routed_with_an_empty_host`（`host = "example.com"` の
ルートと host 条件の無いルートを同じパスに置く）:

- HTTP/1.0・Host 無し: 200・host 条件の無いルートの本文・`Connection: close`、応答の後は EOF まで読める。
- HTTP/1.0・`Host: example.com`: host 条件のルートの応答（変わらない）。続けて接続が閉じる。
- HTTP/1.0・`Connection: keep-alive`・Host 無し: 同じ接続で 2 要求とも 200・`Connection: keep-alive`。
- HTTP/1.1・Host 無し: 400（変わらない）。

| 木（`--features full`、aofish の WSL、2026-12-08） | `b590_h1_http10_without_host_is_routed_with_an_empty_host` |
|---|---|
| 修正の前（3dd04ff3 + 試験だけ） | **失敗**: HTTP/1.0・Host 無しが 400 |
| 修正の後 | ok |

修正の後の木で `cargo test --test standalone_e2e --features full -- b590 b579 b580 b557 b555` も 6 passed。

## ホットパス

受け付ける要求の経路に足したのは、`client_wants_close` の計算の `http10 &&` の判定 1 つだけ（HTTP/1.1 は `http10` が偽で、
`header_has_token` を呼ばずに次の項へ進む）。Host の検査は同じ呼び出しの引数を変えただけで、断る枝の中。

## 関連

- B-579（Host が無い 400 の記録）・RFC 9112 §3.2・付録 C.2.2

## メタ

- 実装・仕様変更時は [AGENTS.md](../../../AGENTS.md) と README の更新を同じ変更単位で行う。
- AI が生成する作業ログ・レポートは [AGENTS.md](../../../AGENTS.md) の **「AI 成果物・ログ・一時ファイル」** に従い **`docs/artifacts/`** に置く（本バックログの個別 md は **仕様・チケット用**）。
