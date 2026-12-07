# F-336: `proxy_on_log` で応答のステータスとヘッダを見せる（全経路。Envoy 互換）

**状態: 第 1 段 実装済み（2026-12-07、feat/v0120-wasm-envoy-compat）。第 2 段（プロキシした応答と要求のヘッダ）は未定。[F-329](F-329-wasm-single-fiber-entry-per-request.md) から分けた（2026-11-26）**

## 現状

- `proxy_on_log` の context は、段の間の `recycle` の後に要求の属性（`set_request_attrs`: `:authority`・`:scheme`・プロトコル・
  メソッド・パス）だけを入れ直したもの。応答のステータス（`response.code`・`:status`）は 0、応答ヘッダは空。要求のそれ以外のヘッダ・
  本文・クライアントのアドレス（`source.address`）も見えない。プロキシした応答・ローカル応答・veil が返したエラー（502 等）のどれでも同じ。
- Envoy の `onLog` は、応答のステータスとヘッダ・トレーラ、要求ヘッダ、接続の属性を見せる（応答ヘッダは読み取りだけ。
  `source/extensions/common/wasm/context.cc`）。アクセスログ・メトリクスを `proxy_on_log` で書く Envoy 向けのフィルタは veil では
  ステータスが 0 になる。
- [F-338](F-338-wasm-envoy-local-reply-and-request-time.md) 段階 A（2026-12-06）から、値の無い `response.code` は 0 ではなく NotFound
  （Envoy と同じ）。同じ理由（段の間で context を空にする。`engine.rs` の `release_session` の `recycle`）で、応答本文・応答トレーラの
  段からも `response.code` は見えず、応答の段の `source.address` は空の文字列。ステータスとクライアントのアドレスを要求の並びに持つなら、
  `on_log` と一緒にこれらの段にも見せる（F-338 で見つけた）。
- F-329 はローカル応答の要求のログの段を要求の段に続けて呼ぶ（1 モジュール・`instance_reuse`）。そこだけ見せるとモジュールの数や
  `instance_reuse` で見え方が変わるので、見え方は今の経路と同じにした（`docs/artifacts/proxy-wasm-perf/gemini/ans-06-design-F-329.md` の
  5-0・5-1）。

## 案（実装の前に設計を詰める）

1. **ステータス**: 要求の並び（`RequestSessions`）に `Cell<u16>` を持ち、ローカル応答を決めたとき（エンジン）・応答ヘッダの段（エンジン。
   段の無いルートはプロトコルの側で応答の頭を作るとき）・veil が返すエラー（プロトコルの側）で置く。ログの段の context に入れる。
   要求ごとの確保は無い。
2. **応答ヘッダ**: ローカル応答は、ヘッダを `std::mem::swap` で context へ貸し、ログの段の間は応答ヘッダの表への書き込みを
   `BadArgument` にする（`response_headers_read_only`。Envoy も読み取りだけ）。呼んだ後に戻す（トラップでも）。プロキシした応答は、
   応答の段の後もヘッダを残すか写すかの費用を測ってから決める（写すなら要求ごとの確保が増える。ログの段を持つモジュールだけにする等）。
3. **要求ヘッダ・クライアントのアドレス**: 同じ考え方で、ログの段を持つモジュールだけに見せるかを決める。
4. 見せる値はモジュールの数・`instance_reuse`・プロトコル・F-329 の経路に関わらず同じにする。

## 受け入れ条件

- `proxy_on_log` から、プロキシした応答・ローカル応答（ヘッダの段・本文の段・応答ヘッダの段・外部呼び出しの応答で決めたもの）・veil の
  エラー応答のステータスが、HTTP/1.1・HTTP/2・HTTP/3、1 モジュールと 2 モジュール、`instance_reuse` の有無のどれでも見える（E2E）。
- 応答ヘッダを見せるなら、ログの段で書き換えても送る応答は変わらない。
- ログの段を持たないモジュールのルートの 1 要求の費用が変わらない（交互 A/B）。
- ガイド（英日）の Proxy-Wasm の章の「`on_log` から見える値」を直す。

## 第 1 段（2026-12-07）

決めたこと（`docs/artifacts/v0120-backlog/plan/plan-detail.md` の F-336 の D1〜D5）:

- D1 (c): 応答のステータスは要求の並び（`RequestSessions::response_status`。`Cell<u16>`）に、エンジンが応答ヘッダの段の入口と
  ローカル応答を返すときに置き、プロトコルの側が送った値で上書きする（`on_request_complete_async(modules, status)`。0 は「分からない」で、
  エンジンの値のまま）。HTTP/3 は `H3BufferedTask::send_msg` が送った頭のステータスを覚える（頭を送らずに終えたら 502）。
- D2 (a): ローカル応答（要求ヘッダ・要求本文・要求トレーラ・応答ヘッダ・応答本文の段、`proxy_on_http_call_response`、`fail_closed` の
  503）は、要求の並びがあればエンジンが返す前にログの段（と削除の段）まで済ませる（`FilterEngine::log_local_response`）。応答ヘッダは
  ログの段の間だけ `std::mem::swap` で context へ貸して戻す（写さない）。F-329 の 1 回の出入りでは `run_chain` が段の前後で貸し借りし、
  戻しは `r?` より前（トラップ・燃料切れ・締切でも戻る）。削除の段には見せない（Envoy の `onDelete` と同じ）。
- D3 (a): プロキシした応答（上流・veil 自身の応答）のヘッダと要求ヘッダは見せない。ガイドに書いた。
- D4 (a): ログの段の context の印（`HttpContext::log_phase`）が立っている間、ヘッダ・トレーラの表への書き込み 4 関数は全部の表で
  `BadArgument`。
- D5 (a): メッシュは範囲外。[F-348](F-348-mesh-wasm-on-log-and-body-phases.md) に分けた。

見せる値: ログの段の `response.code`・`:status`（送った応答のステータス。どこでも分からないときだけ NotFound）、ローカル応答のヘッダ、
`source.address`（`RequestInfo::client_ip`。プロトコルが要求の段に渡すのと同じ `Arc`）。応答本文の段からも `response.code`（要求の並びの
ステータス。`HttpContext::response_code`。応答の表に `:status` は見せない〈Envoy の本文の段の応答ヘッダの表は空〉）と `source.address`
が見える。トレーラの段は要求の並びを使わない（段ごとの context。要求の属性も見えない）ので変えていない（応答トレーラの段の
`response.code` は Envoy にはある）。

計画と違ったこと:

- 応答トレーラの段のローカル応答はプロトコルが送らない（応答の頭の後）ので、エンジンはログしない（ログの段はプロトコルの
  `on_request_complete_async` が送ったステータスで呼ぶ）。要求トレーラの段は要求の並びを受けていなかったので引数を足した。
- 計画の `enter_log_with(status, client_ip)` ではなく、クライアントのアドレスは `RequestInfo` から読む（段ごとに写さない）。
- 段ごとに呼ぶ経路でトラップの前に決めたローカル応答（B-299）と `fail_closed` の 503 も、返す前に新しいインスタンスでログする。

試験: 単体（`src/wasm/tests.rs` の `f336_on_log_tests`、`instance_pool.rs`、`properties.rs`、F-329 の試験の期待値の更新）・適合
（`tests/proxy_wasm_conformance.rs` の `f336_log_phase_maps_are_read_only`）・自己完結型 E2E（`tests/standalone/wasm_on_log_tests.rs`。
HTTP/1.1・h2c・HTTP/2・HTTP/3 × 1 モジュールの `instance_reuse` あり・なし・2 モジュール × プロキシ・要求ヘッダ・要求本文・応答ヘッダ
〈メモリのファイル〉・応答本文・`http_call` の応答のローカル応答・ログの段でトラップするローカル応答・閉じたポートへの 502・`Respond`・
HTTP/1.1 の chunked の上限超過の 413）。

交互 A/B（2026-12-07、aofish〈16 CPU・WSL2〉。656fb1be と第 1 段の release〈cargo 既定の profile〉を `tools/perf/proxy_ab.py --wasm <モジュール>
--rounds 5`。veil は 8 ワーカー〈CPU 0-7〉。`*_proxy_3b` は `/p/` の上流へのプロキシ、`*_wasm_respond` は `Respond` のルート。どちらのルートにも
モジュールがある。値は 5 回の中央値、cpu は veil の CPU µs/要求、errors は全行 0）:

| モジュール | バックエンド | h1 proxy | h2c proxy | h3 proxy | h1 respond | h2c respond | h3 respond |
|---|---|---|---|---|---|---|---|
| ログの段の無い素通し（WAT） | io_uring | 0.978（45.64→46.20） | 0.997（40.32→40.34） | 0.997（41.94→42.09） | 0.981（12.57→12.86） | 0.971（7.71→7.94） | 0.995（10.61→10.68） |
| 同上 | epoll | 0.994（45.76→46.33） | 1.004（40.04→39.95） | 0.991（42.47→42.92） | 0.970（12.26→12.74） | 0.962（7.78→8.09） | 0.980（9.97→10.17） |
| SDK の baseline-filter（`proxy_on_log` あり） | io_uring | 0.980（47.61→48.26） | 0.995（40.48→40.70） | 0.993（43.26→43.62） | 0.976（16.51→17.08） | 0.994（10.54→10.64） | 0.988（12.98→13.14） |
| 同上 | epoll | 0.994（49.94→50.32） | 0.999（40.13→40.25） | 0.986（44.20→44.93） | 0.968（16.38→16.93） | 0.980（10.75→10.95） | 0.991（12.34→12.47） |
| A/A 素通し（同じバイナリ） | io_uring | 1.026（46.13→45.38） | 1.007 | 0.999 | 1.007（13.03→12.82） | 1.008 | 0.995 |
| A/A baseline-filter | io_uring | 0.998 | 0.999 | 1.003 | 1.002 | 0.994 | 0.995 |

（rps の新/旧。括弧は CPU µs/要求の旧→新）プロキシの行は A/A の幅（h1 は ±2.6%）の中。`Respond` の行は h1・h2c で −2〜−4%
（+0.1〜+0.6 µs/要求）で、A/A の幅（±0.8%）を超える。第 1 段が要求ごとに足す処理は、クライアントのアドレスの `Arc` の複製と破棄
（不可分の加算・減算 1 回ずつ）、`Cell` の読み書き数回、ログの段の `Vec` の入れ替え 2 回（ログの段を持つモジュールだけ）で、確保は
増えない。測った差はこれより 2 桁大きく、ログの段の無いモジュールの方が大きく下がる行がある（h2c）ので、ビルドごとのコードの配置の
差（AGENTS.md の計測の原則）と見ているが、同じバイナリの中で切り替える A/B（`--base-env`）では確かめていない。

第 2 段（D3 (b)）を採るときに要るもの（見積もり。測っていない）:

- 残すのは、ルートのモジュールのどれかが `proxy_on_log` をエクスポートし、読む権限（`allow_response_headers_read`・
  `allow_request_headers_read`）を持つときだけ（ロード時に `LoadedModule` へ印。Rust の SDK は `proxy_on_log` を常にエクスポートするので、
  SDK のフィルタのルートでは権限だけが絞り込みになる）。
- プロキシした応答のヘッダ: HTTP/1.1 は `h1_wasm_response_head` が書き出した後に捨てる `Vec` を要求の並びへ移す（確保は増えない）。
  HTTP/3 は `pack_resp_headers` の後に移す（同じ）。HTTP/2 は `apply_h2_wasm_response_headers` の結果を `Bytes` へ移しているので、残すなら
  ヘッダごとに名前と値の 2 回の確保と写しが増える（ヘッダ 10 個で 20 回）。
- 要求ヘッダ: どのプロトコルも要求の段へ `Vec` を値で渡し、上流へ送るヘッダとして使い切る。残すならヘッダごとに 2 回の確保と写し
  （上流へ送る組み立てを借りる形へ変えれば移せる見込み）。
- 要求の並びに `RefCell<Vec<…>>` を 2 つ足し、ログの段で貸す（第 1 段のローカル応答と同じ swap）。

## 関連

- [F-329](F-329-wasm-single-fiber-entry-per-request.md)・[F-327](F-327-proxy-wasm-path-cost.md)・B-408（応答の段・`on_log` の要求の疑似ヘッダ）・[F-338](F-338-wasm-envoy-local-reply-and-request-time.md)・[F-348](F-348-mesh-wasm-on-log-and-body-phases.md)
