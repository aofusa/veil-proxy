# B-723: メッシュが HTTP/2 の上流から HTTP/1.1 のクライアントへ中継する HEAD・204・304 の応答に chunked と終端を付け、接続の応答の列がずれる

**状態: 修正済み（2026-12-21、未リリース。B-701 の見直し〈第 6 段のレビュー〉で見つけた。v0.8.0〈メッシュのデータプレーン〉から v0.11.0 まで同じ）**

## 事象

サービスメッシュのデータプレーン（`src/mesh/`）が HTTP/1.1 のクライアントの要求を HTTP/2 の上流へ送る経路
（`src/mesh/http1.rs` の `forward_to_h2`）は、上流の応答を HTTP/1.1 へ戻すとき、どの応答にも `transfer-encoding: chunked` を
付け、上流の `content-length` を捨て、応答の終わりに終端のチャンク `0\r\n\r\n` を書いていた。要求のメソッドと応答のステータスを
見ていなかった。

- `HEAD` への応答・204・304 は本文を持たない（RFC 9110 §6.4.1）。HTTP/1.1 のクライアントはこれらをヘッダで区切る
  （RFC 9112 §6.3 の 1 番目の規則。`transfer-encoding` があっても本文を読まない）ので、終端の 5 バイト `0\r\n\r\n` がキープ
  アライブの接続の次の応答の先頭として読まれる（応答の列がずれる）。
- `HEAD` への応答・204・304 に上流が DATA を付けると（付けてはならないが、付ける上流はある）、その中身をチャンクにして書いた。
  本文のバイトがそのまま次の応答の前に入る。
- `HEAD` と 304 の `content-length`（表現の大きさ。RFC 9110 §8.6）を捨てていた。

この経路を通るのは、クラスタの上流が HTTP/2 の要求（Istio の `http2_protocol_options`・`h2UpgradePolicy`・`appProtocol` が
`http2`・`grpc` のポート、Linkerd のプロキシの間の HTTP/2 への格上げ〈`l5d-orig-proto`〉）で、クライアントが HTTP/1.1 のとき。

## 影響（セキュリティ）

HTTP/1.1 の接続を使い回すクライアント・前段（ゲートウェイ・別のサイドカー・接続をまとめるプロキシ）から見ると、1 つの応答の
後ろに余分なバイトが続く。

- 上流が普通に答える場合（`HEAD` への HEADERS だけ・204・304）、余分なバイトは決まった `0\r\n\r\n`。次の応答が壊れた応答として
  読まれ、その接続の次の要求が失敗する（多くのクライアント・前段はそこで接続を閉じる。前段では別の利用者の要求が 502 になる）。
  誰でも送れる `HEAD` で起きる。条件付きの GET の 304 もふつうに起きる。
- 本文を持たない応答に上流が DATA を付ける場合、その中身（上流の応答の本文）が次の応答の前に入る。中身を要求の送り手が決め
  られる上流なら、次の要求の応答の形を送り手が作れる（応答の取り違え・密輸の種）。B-722 の、Wasm のフィルタが `HEAD` を `GET` に
  書き換えるルートでは、上流は本文を返すのでいつもこの形になっていた。

## 原因

- `forward_to_h2` の `UpResp::Head` の枝は、ホップバイホップと `content-length` を捨てて `transfer-encoding: chunked` を必ず置いた。
  `UpResp::Data` はいつもチャンクにして書き、`UpResp::Trailers` と応答の終わり（`None`）は終端のチャンクを書いた。
- `git show v0.8.0:src/mesh/http1.rs` の `forward_to_h2`（1431 行目の `put_header(&mut hb, b"transfer-encoding", b"chunked")` と
  1481 行目の `0\r\n\r\n`）、`git show v0.11.0:src/mesh/http1.rs`（1498 行目と 1548 行目）も同じ。

## 修正

- `forward_to_h2` は、クライアントの要求が `HEAD`（`H2Again::head_req`。Wasm のフィルタが `:method` を書き換える前の値）か、
  ステータスが 204・304 なら、応答をヘッダで終える: `transfer-encoding` も終端も書かない。`content-length` は、`HEAD` と 304 は
  上流の値を、どのフィールドも数として読め（`http_utils::parse_content_length_field`。`5, 5` の並びも）全部が同じときだけ 1 つ
  書き、読めない・食い違う値なら書かない。204 は書かない（第 8 段の R8-2。以前は上流の行をそのまま渡し、`abc` や `5` と `6` の
  2 行も届いた）。本文のある応答は今までどおり chunked で、上流の `content-length` は捨てる。
- 第 8 段の R8-1: ヘッダを書いたら上流のストリームはもう読まない（`picked.end(..)` で結果を数え、`out.keep_alive` を決めて
  `Done` で返す。以前はストリームの終わりまで DATA・トレーラを読んで捨てたので、`HEAD` を `GET` に替えるフィルタの前の流し
  続ける上流〈SSE 等〉では、クライアントのキープアライブの接続の次の要求に答えなかった）。ストリームの応答のハンドルを捨てると、
  上流の多重化（`src/http2/upstream_mux.rs`）は次の通りにする（2026-12-21 に読んで確かめた）:
  - まだ開いているストリームだけ RST_STREAM(CANCEL) を送る（925〜928 行目: `st.reset` でも両側が閉じてもいなければ）。上流が
    END_STREAM を送り終えていれば何も送らない。
  - 受けていて渡していない DATA（`resp_queue`）の分の接続のウィンドウを返し（929〜934 行目）、ストリームを表から外す。チャネル
    へ渡した DATA の分は渡したときに返している（956 行目）。
  - 外した後に来る DATA は、知らないストリーム宛てとして接続のウィンドウだけをすぐ返す（762〜766 行目）。HEADERS（トレーラ）は
    HPACK の状態のために復号して捨て、RST_STREAM は無視する。
  - なので接続のウィンドウは減ったままにならず、同じ上流の接続の別のストリームは止まらない。
- HTTP/2 のクライアントの経路（`src/mesh/h2.rs` の `forward`）も、204・304 は HEADERS に END_STREAM を付けて上流の DATA を中継
  しない（以前は 204・304 に付いた DATA をそのまま送った。`HEAD` の DATA は HTTP/2 の接続の層が捨てる〈B-266〉。B-722 で
  `HEAD` も HEADERS で終える）。
- 1xx は最後の応答として来ない（上流の多重化〈`http2::upstream_mux`〉が中間の応答を捨てる）ので、この経路に 1xx の枝は無い。

## 試験

- `mesh::http1::tests::no_body_responses_from_an_h2_upstream_end_on_the_head`（Wasm の無いビルドでも回る）: HTTP/2 の上流の代わり
  （`mesh::testing::h2_upstream`。パスで 200・204・304 を選び、`/rude` は本文を持たない応答にも DATA を付ける）へ、キープ
  アライブの接続で `HEAD` の後に GET、条件付きの GET（304）の後に GET、204 の後に GET を送り、応答を厳密に区切って読む
  （`mesh::testing::h1_exchange`。応答の前・最後の応答の後に余分なバイトがあれば落ちる）。DATA を付ける上流でも 3 つとも。
- `mesh::h2::tests::no_body_responses_from_an_h2_upstream_carry_no_data`: HTTP/2 のクライアントで、204・304・`HEAD` の応答に
  DATA が届かない（上流が付けても）。
- 第 8 段（R8-3）で足した:
  - HTTP/2 のクライアントの試験はフレームの単位で読む（`mesh::testing::h2_frames`。生の HTTP/2 のクライアントで、END_STREAM が
    HEADERS に付いたか・DATA のフレームの数・トレーラ・RST_STREAM を記録する）。以前の読み手（多重化の層を通す）は空の DATA を
    渡さないので、END_STREAM が空の DATA に付いても見分けられなかった。`HEAD`・204・304 で END_STREAM が HEADERS に付き、DATA の
    フレームが 0 であることを見る（`no_body_responses_from_an_h2_upstream_carry_no_data`・`relay_body_follows_the_method_the_client_sent`・
    `local_reply_204_has_no_length_and_no_data`）。
  - 本文を持たない応答の後に、上流がトレーラを送る（`/trailers`）・RST_STREAM を送る（`/reset`）経路を、HTTP/1.1 と HTTP/2 の
    クライアントの両方で。
  - フィルタが `HEAD` を `GET` に替え、上流がストリームを終えずに本文を流し続ける（`/stream`）: HTTP/1.1 はキープアライブの
    接続の次の要求に答え（`mesh::http1::tests::a_no_body_response_does_not_wait_for_a_streaming_upstream`）、HTTP/2 は HEADERS で
    終わる（`relay_body_follows_the_method_the_client_sent`）。
  - R8-2: 上流の `content-length` が同じ 2 行（`/cl/agree`）・並び（`/cl/list` の `5, 5`）なら 1 つの `5`、食い違う 2 行
    （`/cl/differ`）・数でない値（`/cl/bad`）なら書かない（`HEAD` と 304 で）。

## 確かめ

aofish（WSL2・glibc）で 2026-12-21 に回した。B-722〜B-725 と送ったバイト数（[B-701](B-701-mesh-local-reply-body-on-head-and-204.md)
の「関連」）の作業（第 7 段）の木は、base 53919b6d に累積の差分（作業用のパッチ `wasmattr11.patch`、md5
`08b9c7034b17072cbbf49587e128771e`。下の clippy の 3 件を直して整形を当てたもの）を当てたもの。B-722・B-724・B-725 の確かめは
この節の共通の検査を指す。

- 直す前に落ちること（base 53919b6d の `forward_to_h2` に、第 7 段の試験の前提 `src/mesh/testing.rs` と、
  `no_body_responses_from_an_h2_upstream_end_on_the_head` と同じ中身の作業用の試験 4 件を置いた。`full,mesh-istio,mesh-linkerd`）:
  4 件とも落ちる。
  - `HEAD` の後に GET・304 の後に GET・204 の後に GET: 終端の `0\r\n\r\n` が次の応答の頭として読まれ、試験の読み手が状態行 `0`
    で落ちる（「start byte index 9 is out of bounds for string of length 1」。読み手の「応答の前の余分なバイト」の判定は 7 バイト
    から働くので、5 バイトの終端は状態行として読まれる）。
  - `HEAD` への応答に DATA を付ける上流: 「stray bytes before a response: "5\r\nhello\r\n0\r\n\r\n"」で落ちる（上流の本文が
    チャンクになって次の応答の前に入る）。
- 第 7 段の木で、直した形を環境変数で直す前の形に戻せる同じビルドの変異（作業用の台本。変異は試験の後で戻した。
  `full,mesh-istio,mesh-linkerd`。新しい試験 14 件を回し、ログの中身で判定）:
  - 変異なし: 14 件とも通る。
  - `HEAD` への応答も本文のある応答として中継する（`R7_B723_HEAD`）: `mesh::http1::tests::no_body_responses_from_an_h2_upstream_end_on_the_head`
    が上と同じく状態行 `0` で、`mesh::http1::tests::relay_body_follows_the_method_the_client_sent` が「stray bytes before a
    response: "5\r\nhello\r\n0\r\n\r\n"」で落ちる。HTTP/2 のクライアントの試験は通る（`HEAD` の DATA は接続の層が捨てる。B-266）。
  - 204（`R7_B723_204`）・304（`R7_B723_304`）も本文のある応答として中継する: それぞれ
    `mesh::http1::tests::no_body_responses_from_an_h2_upstream_end_on_the_head`（状態行 `0`）と
    `mesh::h2::tests::no_body_responses_from_an_h2_upstream_carry_no_data`（「/rude/204: no DATA」・「/rude/304: no DATA」。DATA が
    1 つ届く）が落ちる。
  - 送ったバイト数を本文の大きさに戻す（`R7_SENT`）: `mesh::l7::tests::body_sent_counts_what_the_writer_sends` が落ちる
    （HEAD の 3 バイトの本文を 3 と数える）。
  - B-722・B-724・B-725 の変異はそれぞれの確かめに書いた。どの変異でも、落ちるのはその変異の試験だけ。
- 第 7 段の共通の検査（同じ木）:
  - `cargo fmt --all -- --check` と、clippy `--all-targets -D warnings`（`full,mesh-istio,mesh-linkerd`・
    `mesh-istio,mesh-linkerd,epoll,wasm`・`full`）は通る。
  - 新しい単体の試験 14 件を 20 回: io_uring（`full,mesh-istio,mesh-linkerd`）は 20 回とも 14 件通る。epoll
    （`full,epoll,mesh-istio,mesh-linkerd`）は 20 回とも `mesh::h2::tests::no_body_responses_from_an_h2_upstream_carry_no_data` の
    スレッドの終わりで「cannot access a Thread Local Storage value during or after destruction: AccessError」「fatal runtime error:
    thread local panicked on drop, aborting」となり、試験のバイナリごと止まる（SIGABRT。下の B-729）。止まる 1 件を除く 13 件を
    epoll で 20 回（同じ木）: 20 回とも止まる。
    - HTTP/2 の上流の接続をプールに残すほかの 3 件も、スレッドの終わりに同じ AccessError で止まる
      （`mesh::http1::tests::no_body_responses_from_an_h2_upstream_end_on_the_head` は 20 回とも。
      `mesh::{http1,h2}::tests::relay_body_follows_the_method_the_client_sent` は 20 回のうち 5 回ずつ。ほかの回は先に別の試験で
      止まった）。
    - 入出力の無い 5 件（`mesh::l7`・`mesh::xds::translate`・`mesh::linkerd::discovery`・`wasm::host::stream` の 2 件）は 20 回とも
      通る。`plugin_reply_*` の 4 件は、止まる前に終わった 16〜17 回とも通る（落ちた回は無い）。
      `wasm::tests::failure_policy_tests::local_response_status_outside_200_to_599_is_500` は止まる前に終わった回が無い（epoll の
      結果は無い）。
    - 止まる 1 件だけを直列（`--test-threads=1`）で 2 回: 2 回とも止まる。バックトレース（`RUST_BACKTRACE=1`）は、glibc の
      `__call_tls_dtors` が reactor の `ExecutorState` のスレッドローカルを破棄し、残ったタスク（`http2::upstream_mux::run_actor`
      の `wait_for_work`）の `runtime::reactor::timer::Sleep` の Drop が、先に破棄されたタイマのスレッドローカル
      （`RefCell<TimerState>`）を `with` で触って落ちる。glibc でも epoll の単体試験は止まる（io_uring は止まらない）。
  - 自己完結型 E2E の `wasm_attribute_tests::b724_b725_plugin_reply_fields_and_status_on_{http1,h2c,http2,http3}` を 20 回:
    `full`・`full,epoll` とも 20 回とも 4 件通る。
  - 触った領域の試験の 1 回ずつ（単体の `mesh::`・`wasm::` の該当のモジュール、`wasm_attribute_tests`）は下の GitHub が回した。
- GitHub（中間の統合 b904b9b2。main 225d19fd に第 7 段の中間の木〈木のハッシュ 2e3f6c03〉と `cargo fmt` を当てたもの）:
  - ci は "clippy (full)" を除いて全部成功（単体〈新しい試験を含む〉・メッシュの feature のジョブ・自己完結型 E2E の両方の
    バックエンド〈`b724_b725_*` を含む〉・Windows・macOS）。"clippy (full)" は新しい試験のコードの `clippy::err_expect` 3 件
    （`mesh::xds::translate::tests` の `.err().expect(..)`）で落ちた。`.expect_err(..)` に直し、上の木で 3 つの組の clippy が通る。
  - bindings は成功。
  - nightly はメッシュの E2E の 2 つのジョブを除いて成功。その 2 つは、クラスタを作る前の musl のイメージのビルドの単体試験の段
    （`mesh-istio,mesh-linkerd,epoll,wasm`）で、上の epoll と同じく `mesh::h2::tests::no_body_responses_from_an_h2_upstream_carry_no_data`
    が止まって落ちた（直列のやり直しでも）。
- B-729 との関係: 止まるのはこの件の誤りではない。第 7 段の試験のうち HTTP/2 の上流の接続をプールに残す 4 件が初めて、その
  接続（多重化のアクタのタスク）をスレッドの終わりまで生かし、スレッドローカルの破棄の中で別のスレッドローカルを `with` で触る
  Drop（タイマの `Sleep`・HTTP/2 のバッファのプール）を表に出した。B-729 として起票され、別の担当が main で直している。試験の側
  では避けない。epoll の単体試験と、メッシュのイメージのビルド（musl・epoll の単体試験の段）は B-729 の修正が要り、この束の
  メッシュの E2E（nightly のメッシュの E2E のジョブ）と epoll の新しい試験の繰り返しは B-729 の後に回す。

## 関連

- [B-701](B-701-mesh-local-reply-body-on-head-and-204.md)（メッシュが自分で作る応答の HEAD・204。この件は中継した応答）
- [B-722](B-722-mesh-relay-body-decided-by-rewritten-method.md)（フィルタがメソッドを書き換えた要求の中継）
- [B-266](B-266-head-local-responses-send-body.md)（HTTP/2 の接続の層が HEAD への応答の本文を捨てる）
- [B-727](B-727-mesh-chunked-responses-to-http10-clients.md)（同じ経路が HTTP/1.0 のクライアントにも chunked で返す。未着手）
- [B-729](B-729-drop-at-thread-exit-touches-destroyed-thread-locals.md)（スレッドの終わりの破棄の中で、スレッドローカルを `with` で
  触る Drop。この件の HTTP/2 の試験が表に出した。別の担当が直した）
- [B-736](B-736-wasm-local-reply-framing-headers.md)・[B-737](B-737-h2-h3-local-reply-204-304-body.md)・
  [B-738](B-738-config-local-status-1xx.md)・[B-745](B-745-wasm-local-reply-header-values.md)・
  [B-746](B-746-wasm-forwarded-header-map-framing.md)（第 8 段で足した・見つけた件）
- [F-339](../features/F-339-v0120-user-docs-review.md) のリリースノートへ渡す表（セキュリティの修正）
