# B-643: B-586 の自己完結型 E2E のアクセスログの大きさの確認が前方一致（試験の側）

**状態: 修正済み（2026-12-12、fix/v0120-h3-followups。第 11 波の見直しで見つけた。試験だけ）**

## 事象

- `b586_h2_midstream_413_is_logged_once`（`tests/standalone/route_preview_tests.rs`）は、アクセスログの行が
  `"status":413` と `"resp_body_size":24` を含むかで確かめていた。`"resp_body_size":240` のような値でも通る（B-619 で
  ほかの試験から除いた形が残っていた）。要求の本文の大きさは見ていなかった。

## 修正

- `assert_access_log_sizes`（B-619。ステータス・要求の本文・応答の本文を数として比べる）に替えた。要求の本文は上限を超える前に
  受けた 1 つ目の断片（`B554_LIMIT` の 6 割 = 600）、応答の本文は 24（`Request Entity Too Large`）。method・User-Agent の確認は残した。

## 確認

- 自己完結型 E2E を io_uring・epoll で繰り返した（[B-648](B-648-h3-reset-inside-data-frame-treated-as-end-of-body.md) の「確認」と同じ組）。

## 関連

- B-586・[B-619](B-619-b588-b589-followups-header-table-and-untested-exits.md)
