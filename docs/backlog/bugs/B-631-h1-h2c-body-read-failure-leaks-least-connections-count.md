# B-631: HTTP/1.1 の h2c の上流で、本文を読めなかった要求が Least Connections の接続の数を戻さない

**状態: 修正済み（2026-12-09、fix/v0120-wave10-review-fixes）**

（2026-12-09 に B-600〜B-602 の見直しで報告された。コードの読みで確かめた。B-420 で入った〈本文を読む枝は v0.11.0 には無い。リリース済みの版には無い〉）

## 事象

- `handle_proxy`（`src/proxy/forward.rs`）は、上流のサーバを選ぶと `server.acquire()` で接続の数を 1 増やし、中継の結果を受けた後の
  共通の箇所で `server.release()` と `upstream_group.record_request(…)` を呼ぶ。
- h2c の上流（`use_h2c = true`・gRPC 等）へ中継する枝で、見出しの時点で揃っていない本文を `read_h2c_request_body` で読めなかった
  （クライアントが閉じた・止まった・上限を超えた・チャンクの形の誤り）要求は、413・400 を書いた後、`let result = …` の式の途中から
  `return` していた。共通の箇所の `release()` を飛ばし、選んだサーバの接続の数が 1 増えたまま残った（`record_request` も呼ばない）。
- どのクライアントでも、本文を途中で止める要求を送るたびに 1 ずつ増やせる。Least Connections（`least_conn`）の選択は、再起動まで
  そのサーバを避け続ける（増えた数は戻らない）。

## 修正

- 本文の読み取りの結果を `Result<&[u8], u16>` にし、失敗の枝は 413・400 を書いて `Some((client_stream, status, 0, true))` を値として返す
  （`return` しない）。共通の箇所の `server.release()` と `record_request` を通る。gRPC の上限超過の 413（同じ枝の上の段）は、以前から
  値として返して共通の箇所を通っていた。
- `record_request` は `status < 500` を成功として数える（413・400 はクライアントの誤りなので、上流の失敗に数えない。gRPC の 413 と同じ）。
  ハーフオープンのサーキットブレーカーが `allow()` で取った試しの枠も、`record_request` で返る（以前は返らずに枠が残った）。
  クライアント側の失敗を試しとして数えてよいかは [B-627](B-627-h1-client-body-failures-answered-502-and-counted-as-upstream-failures.md)
  の話（ここでは gRPC の 413 に合わせた）。
- 読み捨ては閉じる箇所で記録の後に行う（`defer_body_drain`。[B-613](B-613-h1-chunked-413-recorded-after-the-drain.md)）。

## 確認

コードの読み（試験は足していない。Least Connections の接続の数は外から見えず、見えるのは選択の偏りだけで、h2c の上流のサーバを
2 つ立てる自己完結型 E2E の部品が無い）: 修正の後の `handle_proxy` で、`acquire()` の後の出口は全部 `let result = …` の値になり、
`server.release()`（`src/proxy/forward.rs` の `handle_proxy` の終わり）を通る。`H1ViaH2::Done` の枝（HTTP/2 の上流）は以前から自分で
`release()` を呼んで戻る。`cargo clippy --all-targets --features full -- -D warnings` が通ること（式の型）と、B-580 の自己完結型 E2E
（`b580_h1_grpc_body_limit_413_is_delivered`。同じ枝の gRPC の 413）が通ることを確かめた（下の「確認の結果」）。本文の読み取りの失敗の
枝そのものを通す試験は無い。

### 確認の結果

aofish の WSL、debug ビルド、2026-12-09。見直しの後の木（64bf1fa8 + 見直しの変更）。

- `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`（`--features full`・`full,epoll`・`full,mesh-istio,mesh-linkerd`・
  `--no-default-features`）、`cargo check --no-default-features --features http2`、`cargo doc --no-deps --no-default-features
  --features full,api`（`RUSTDOCFLAGS=-Dwarnings`）が通った。
- 単体（`--lib`）は `full` で 1615・`full,epoll` で 1573、`integration_tests` は 63、`standalone_e2e` は `full`・`full,epoll` とも 162、
  どれも通った。
- 新しい・変えた試験（`standalone_e2e` の `b592 b593 b599 b600 b601 b602 b626 b628 b632`）を io_uring で 20 回・epoll で 10 回、どれも
  通った。
- この票の枝を通す試験は無い（コードの読み）。`b580_h1_grpc_body_limit_413_is_delivered` は上の全体の実行で通った。

## ホットパス

変わらない（失敗の枝の中だけ。成功の枝は `Ok(&full_body)` を同じ式で受ける）。

## 関連

- F-06（Least Connections・サーキットブレーカー）・B-420（h2c へ本文の全量を送る）・B-580（gRPC の 413 の読み捨て）・B-613・B-627
