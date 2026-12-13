# B-613: HTTP/1.1 の chunked の本文の上限超過の 413 が、読み捨て（最大 2 秒）の後に記録される

**状態: 修正済み（2026-12-09、fix/v0120-wave10-review-fixes）**

（2026-12-09。B-599 の作業で見つけた。コードの読みで確かめた。B-600〜B-602 の見直しで、同じ形の箇所があと 3 つ報告された）

## 事象

- 中継のルートで chunked の本文が上限を超えたときの 413（B-555。`src/proxy/transfer.rs` の `reply_chunked_too_large`）は、
  413 を書いた後、その場で `lingering_drain_before_close` を待ってから戻る。
- アクセスログとメトリクスへの記録は呼び出し側が戻り値を受けてから行うので、記録の時刻と所要時間に、読み捨ての時間
  （クライアントが送り続ければ最大 2 秒）が含まれる。
- B-599 で、同じ形だった「本文の読み捨てに失敗した 400」は、印（`defer_body_drain`）を付けて戻り、要求の処理のループの
  閉じる箇所で記録の後に読み捨てる形に直した。起票の時点では「`reply_chunked_too_large` だけが残っている」と書いたが、
  見直しで同じ形の箇所があと 3 つ見つかった（下の「修正」の表の 2〜4）。

## 影響

- 413 の行の所要時間が実際の応答より長く出る（最大 2 秒）。大きすぎる送信が多いときの遅延の統計がずれる。
- 動きは正しい（応答は届く・接続は閉じる）。

## 修正

応答を書いた後その場で `lingering_drain_before_close` を待ってから、記録するステータスを返していた 4 か所を、印
（`defer_body_drain`）を付けて返す形にした。読み捨ては `handle_requests` の閉じる 1 か所が記録の後に行う（B-599・B-600 と同じ）。

| # | 箇所 | 応答 |
|---|---|---|
| 1 | `reply_chunked_too_large`（`src/proxy/transfer.rs`。HTTP/1.1・TLS の上流への中継の chunked の上限超過） | 413 |
| 2 | `handle_proxy` の h2c の上流の枝の gRPC の上限超過（`src/proxy/forward.rs`。`Content-Length` が 1 MiB を超える gRPC） | 413 |
| 3 | `handle_proxy` の h2c の上流の枝の本文の読み取りの失敗（`read_h2c_request_body` の `Err`。上限超過・途中で閉じた・止まった・形の誤り） | 413・400 |
| 4 | `handle_backend` のハンドラ（API ライブラリ）の本文の読み取りの失敗（`src/proxy/h1.rs`） | 413・400 |

3 は、あわせて `return` をやめて値で返し、共通の `server.release()` と記録を通すようにした（[B-631](B-631-h1-h2c-body-read-failure-leaks-least-connections-count.md)）。
同じ見直しで、本文の途中の 408 が読み捨ての印を付けていなかったのを直した（[B-632](B-632-h1-body-timeout-408-closes-without-drain.md)。
その場で読み捨てる形でもなかった）。

`handle_requests` の中で閉じる枝（見出しの段の断り・ルートの無い 404・Proxy-Wasm のローカル応答 等）は、その場で記録してから
読み捨てる（順は正しい。変えていない）。`src/proxy/` の `lingering_drain_before_close` の呼び出しは、修正の後は `handle_requests` の中だけ。

## 確認

- `cargo clippy --all-targets --features full -- -D warnings`（関数の中の await が減っただけで、戻り値は同じ）。
- B-555・B-580・B-593・B-599 の自己完結型 E2E（413・400 が届き、記録が 1 回ずつ）が通ること（下の「確認の結果」）。
- 「読み捨ての最中に記録済み」を見る試験は B-593 の 400 にだけある。1〜4 の箇所には足していない（記録の時刻を外から見る部品が
  メトリクスの取得だけで、読み捨ての最中に取るには B-593 と同じ送り手が要る）。

### 確認の結果

aofish の WSL、debug ビルド、2026-12-09。見直しの後の木（64bf1fa8 + 見直しの変更）。

- `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`（`--features full`・`full,epoll`・`full,mesh-istio,mesh-linkerd`・
  `--no-default-features`）、`cargo check --no-default-features --features http2`、`cargo doc --no-deps --no-default-features
  --features full,api`（`RUSTDOCFLAGS=-Dwarnings`）が通った。
- 単体（`--lib`）は `full` で 1615・`full,epoll` で 1573、`integration_tests` は 63、`standalone_e2e` は `full`・`full,epoll` とも 162、
  どれも通った。
- 新しい・変えた試験（`standalone_e2e` の `b592 b593 b599 b600 b601 b602 b626 b628 b632`）を io_uring で 20 回・epoll で 10 回、どれも
  通った。
- この票の箇所だけを戻す変異は置いていない（「読み捨ての最中に記録済み」を外から見る部品が無い）。B-555・B-580・B-593・B-599 の
  自己完結型 E2E は上の全体の実行で通った。

## ホットパス

変わらない（断る枝の中だけ。関数の中の `await` が 1 つ減る）。

## 関連

- [B-599](B-599-h1-remaining-close-without-drain-paths.md)（同じ形の 400 を直した）・B-555・B-593
