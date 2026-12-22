# B-707: HTTP/1.1 のユーザー空間の中継で、`client_body_timeout_secs` より長くかかる `Content-Length` のアップロードが、本文が届き続けていても 408 で切られる

**状態: 修正済み（2026-12-20。W17a の 5 段目。1〜4 段目の見直しで、利用者が v0.11.0 から続く欠陥として起票。6 段目で、本文を
使わないルートの読み捨てにも当て、試験を直した）**

**優先度: P2**

## 事象

- HTTP/1.1 の `Content-Length` の要求の本文の上流への中継（`proxy_http_request_with_compression`〈`src/proxy/compress.rs`〉・
  `proxy_https_request_with_compression`〈`src/proxy/https.rs`〉・`proxy_request_buffered`〈`src/proxy/buffered.rs`〉）は、中継の
  全体（`transfer_exact_bytes`）をルートの `client_body_timeout_secs`（既定 30 秒）の `timeout` で包んでいた（B-632 より前から）。
- 本文が届き続けていても、中継を始めてから 30 秒で 408 にしていた。v0.11.0 は 408 を応答として成功に数えた（B-627 の 1〜4 段目
  では記録しない終わり）。
- 同じ外側の期限は、veil が上流への書き込みを待っている間（上流が本文を読まなくなった）にも切れ、上流の失敗をクライアントの 408 に
  していた（上流の書き込みの期限 `WRITE_TIMEOUT` も 30 秒なので、外側の期限が先に切れる）。
- `client_body_timeout_secs = 0` は届くのを待たずに 408 だった（期限 0 の `timeout` は最初の読み取りが待ちになった時点で切れる）。
- 対象: splice の経路（Linux の平文・kTLS のクライアントで、上流が平文、圧縮・キャッシュの保存・`[route.buffering]`・Proxy-Wasm・
  CORS の無いルート）以外の全部（TLS のクライアント・TLS の上流・Linux 以外など）。splice の経路は v0.11.0 では固定の 30 秒の
  待ちごとの期限だけで、W17a の 3〜4 段目で同じ全体の期限を掛けてしまった（B-627。5 段目で直した）。

## 影響

- `client_body_timeout_secs` の利用者の文書（`docs/guide/routing.md`）の意味は「要求本文が届かなくなってから打ち切るまで」。
  HTTP/2・HTTP/3 はその意味で効き、移行の文書（`migration-nginx.md`）は nginx の `client_body_timeout`（2 回の読み取りの間の
  期限）に対応させている。HTTP/1.1 のこれらの経路だけ、既定の 30 秒より長くかかる健全なアップロード（大きなファイル・遅い回線）を
  途中で切っていた。
- 上流が本文を読まなくなった（止まった・詰まった上流）とき、上流の失敗として記録されず、サーキットブレーカー・外れ値の排除が
  効かなかった。

## 修正

- 外側の `timeout` をやめ、ルートの本文の期限をクライアントの読み取りの待ちごとに掛ける（`transfer_exact_bytes` の引数 `idle`。
  `transfer::body_idle_timeout`。届けば次の待ちで数え直す）。切れたら `ClientStalled`（408。B-627: 上流の失敗に数えない）。
- 上流への書き込みの待ちは `WRITE_TIMEOUT` のままで、切れたら `BodyEnd::Upstream` → 502（上流の失敗として記録する）。
- 0 はルートの値なし（`READ_TIMEOUT`、30 秒）。大きすぎる値は溢れない上限に抑える（以前は秒の値をそのまま時刻に足して、2^63 秒を
  超える値でタイマーを作るときに panic し得た）。
- 同じ規則を HTTP/1.1 の全部の本文の読み手に当てた（chunked・splice・h2c の上流・Proxy-Wasm・ハンドラ。B-697・B-627）。
- 6 段目（5 段目の見直しの s5-3。v0.11.0 から）: 本文を使わないルート（Respond・File・Memory・Redirect）が応える前に本文を読み捨てる
  `drain_request_body`（`handle_backend`）は、固定の `READ_TIMEOUT`（30 秒）を待ち、止まった本文に 400 を返していた（5 段目の
  文書の「全部の本文の読み手」に入っていなかった）。待ちごとの期限を引数（`idle`）にし、応える前の読み捨てはルートの
  `client_body_timeout_secs`（`body_idle_timeout`）、期限切れは `BodyDrain::Stalled` → 408 にした。応えた後の読み捨て
  （Proxy-Wasm のローカル応答の後）は応答を済ませているので `READ_TIMEOUT` のまま。変えたのはこの関数・結果の型の 1 つ
  （`Stalled`）・写し方（`body_drain_refusal`）・呼ぶ 2 か所だけ。
- 費用: 外側の `timeout`（とその `Sleep`。TLS の上流の経路は `select_biased!` で `sleep` を毎回作っていた）が無くなった分だけ減る。
  待ちごとのタイマーは以前の `READ_TIMEOUT` と同じ数。
- 文書: `routing.md`（英日）の表に「全体の時間の上限ではない」「HTTP/1.1 で上流が読まなくなったら 502」「0 はルートの値なし」を
  書き足した。`examples/config.toml` の `client_body_timeout_secs` の説明も同じ。`docs/dev/protocols-and-proxy.md` に規則
  （本文の期限はクライアントの側の idle の期限、上流への書き込みを包まない）。

## 振る舞いの変化（利用者に有利）

- 期限より長くかかっても届き続けている `Content-Length` の本文を打ち切らなくなった。上流が読まなくなった本文は 30 秒の後に
  502（記録する）。期限 0 で届くのを待たない 408 にならない。本文を使わないルート（Respond・File・Memory・Redirect）で止まった
  本文は、ルートの期限の後に 408（以前は固定の 30 秒の後に 400）。F-339 の表に書いた。
- 少しずつ送り続けて接続を持ち続けるクライアント（slow POST）には、この期限だけでは備えにならない。全体の期限・最低の速さは
  F-378。

## 確認

- 自己完結型 E2E（`tests/standalone/route_preview_tests.rs`。Unix だけ: このファイルの `std::net` の取り込みが Unix だけ）:
  - `b697_b707_request_body_timeout_is_idle_on_every_h1_path`（B-697 の票）: 期限 1 秒の 5 つの経路へ、期限の約 3 倍かかる本文・
    少しずつ届く本文が 200、止まった本文が期限の後に 408 で上流の失敗に数えない、期限 0 のルートで 1.5 秒止まる本文が 200。
    6 段目で `Respond` のルート（`/r/`）も足した（届き続ける本文は 200、止まった本文は期限の後に 408）。
  - `b707_upstream_that_stops_reading_the_body_is_an_upstream_failure`: 期限 1 秒の 4 つの経路（splice・圧縮のあるルート・
    `buffering = "full"`・TLS の上流）で、上流が見出しの後に本文を読まなくなり、クライアントは全速で送り続ける。クライアントは
    502 を受け（408 でない）、`failure_threshold = 1` のブレーカーが開く（上流の失敗として記録された）。`WRITE_TIMEOUT` を待つので
    約 30 秒かかる。5 段目の見直し（s5-1）: 256 MiB の宣言が HTTP/1.1 の経路を見る前の 10 MiB の断りに当たり、上流へ届かずに
    いつも 413 で落ちていた（B-709）。6 段目で B-709 を直し、4 つのルートの `max_request_body_size` を 256 MiB に上げた。本文は
    大きいまま（上流の側〈上流の受信のバッファ・veil の送信のバッファ・splice のパイプ〉とクライアントの側を全部埋めるまで
    クライアントが送り終えないため。ループバックのバッファは自動で数 MiB まで育ち、合わせて 10 MiB を超え得る。試験の注釈に書いた）。
- 既存の `b632_h1_body_timeout_408_is_delivered_while_the_body_is_sent` は全体の期限を前提にしていた（送り続けるクライアントが
  1 秒で 408 を受ける）ので書き直した: 本文の一部を送って止まり、408 を読んだらすぐに送るのを再開して読み捨ての間に送り続け、
  408 と閉じ方（RST でない）を見る（B-632 の確かめたいこと〈408 の後の読み捨て〉はそのまま）。
- 単体 `b707_body_readers_use_an_idle_timeout`（`src/proxy/h1.rs`）。6 段目: `drain_request_body_returns_pipelined_bytes` に、渡した
  期限で `Stalled` になる場合（`Content-Length`・chunked）、`body_drain_refusal_maps_each_outcome` に 408 を足した。
- W17a の検証（全体の試験・20 回・計測・戻し）は B-627 の票の「W17a の検証（共通）」。この票の分: 20 回（`b707`・単体の `b707_body_readers`・`drain_request_body`・`body_drain_refusal`）、5 段目の木で
  `b697_b707`（`/r/`）と `b707_upstream`（413）が落ちること、変異 m6・m7・m10（共通の節の「戻しと変異」）。
- 統合の後（2026-12-21）: 単体 `b707_body_readers_use_an_idle_timeout` が FreeBSD のゲスト（負荷 12 の KVM のホスト、
  `proxy::`・`resilience::`・`l7::` の単体を並べて走らせた）で、少しずつ届く `Content-Length` の本文に `ClientStalled` を返して
  落ちた。期限 400ms・書く間隔 150ms で、書くスレッドが試験の起動の重なりで 250ms 以上寝過ごした（試験の余裕の不足。reactor の
  `timeout` は読み取りを先に見るので、届いたバイトがあるのに止まったとは言わない）。期限を 1.5 秒・間隔を 250ms・7 回（1.75 秒）
  にして 1.25 秒の余裕を取り、小さな場合（それぞれ自分のソケットの組と書くスレッド）を 1 つの実行器で並べて走らせる形に
  した（約 8 秒から約 2 秒）。確かめ（aofish、16 コア）: io_uring 20/20（1.81〜2.23 秒）・epoll 20/20（1.75〜1.99 秒）、
  同じ試験のバイナリの単体全部を回し続ける組を 2 本並べた中（負荷 8）で 5/5（1.76〜1.82 秒）と 8 本並べた中（負荷 102）で
  5/5（1.76〜1.80 秒）。変異 m6（`read_full_request_body` が 30 秒の `READ_TIMEOUT`）は止まった本文の場合の
  「期限の内に止まったと言う」の確かめ（30.05 秒）で、m7（`body_idle_timeout(0)` が 0）は期限の確かめ（`left: 0ns`）で落ちる。

## 関連

- B-632（408 の読み捨て。外側の期限はここから）、B-627、B-697、B-274（HTTP/2・HTTP/3 のルートの本文の期限）、F-378、
  B-709（HTTP/1.1 の 10 MiB の天井。この票の試験が上流へ届かなかった原因）
