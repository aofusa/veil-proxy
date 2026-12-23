# B-920: （確かめた結果は「起きない」）`[http2] enable_connect_protocol` を有効にすると、メッシュの HTTP/2（`src/mesh/h2.rs`）は拡張 CONNECT（RFC 8441）を受けるが、`:protocol` を読まず、素の CONNECT として扱う見込み

**状態: 問題なし（2026-12-23 に事実を確かめた。メッシュは `[http2]` を読まず、拡張 CONNECT を広告も受理もしない。製品のコードは変えず、守りの試験を足した）**。優先度 P2 → 閉じる。

## 内容

- `[http2] enable_connect_protocol` を有効にすると、メッシュの HTTP/2（`src/mesh/h2.rs`）は拡張 CONNECT（RFC 8441）を受けるが、`:protocol` を読まず、素の CONNECT として扱う見込み。確かめること: (a) メッシュのリスナーが SETTINGS_ENABLE_CONNECT_PROTOCOL を広告するか (b) 拡張 CONNECT の要求（`:protocol = websocket`・`:path`・`:scheme` つき）が、どの経路（L7 の認可〈パスの条件〉・ルートの選択・上流）で処理されるか = **パスで絞る認可を、拡張 CONNECT で外せないか** (c) 上流へ何が届くか（素の TCP のトンネルか、WebSocket の握手か）。
- 見つけた所: 2026-12-23 起票。M12 の担当のコードの読みだけ = **事実の確かめから**。認可の境界に関わり得るので P2 で置く
- 直し案: 事実の確かめ（単体の試験で (a)〜(c) を観測）→ 認可を外せるなら P1・セキュリティ（F-339）。外せないが動きが誤り（WebSocket にならない）なら P3 で、メッシュでは広告しない・拒む（501）か、正しく中継するかを決める。

## 確かめた事実（2026-12-23）

**認可もルートの評価も、拡張 CONNECT では外せない。** 票の前提（`[http2] enable_connect_protocol` を有効にすると受ける）は、今の
メッシュでは成り立たない。

- (a) **広告しない。有効にする手段も無い**: メッシュは Envoy か linkerd2-proxy として起動した時だけ動き（`src/entry.rs`）、どちらの
  起動も veil の TOML を読まずに `RuntimeConfig::default()` を `CURRENT_CONFIG` に入れる（`src/mesh/envoy/mod.rs`・
  `src/mesh/linkerd/mod.rs`。変えるのは kTLS だけ）。`src/mesh/h2.rs` の `serve` は、受信も送信も同じ関数で、その `http2_config`
  （既定の `enable_connect_protocol = false`）を使う。TOML で動く veil は、メッシュのリスナーを持たない。Linkerd の管理ポートと
  tap の HTTP/2 も同じ設定を使う。
- (b) **認可とルートの前に断る**: 広告していない接続の `:protocol` は、`Http2Connection::validate_request_headers` が未知の疑似
  ヘッダとしてストリームの PROTOCOL_ERROR にする（RFC 8441 §3 のとおり）。要求の処理（`MeshH2Service`）へ渡らず、同じ接続の次の要求は続く。
- (c) **上流へは何も届かない。**

素の CONNECT（`:scheme`・`:path` なし）は、Envoy として動く時だけ受ける（`ALLOW_CONNECT`。ambient の waypoint の HBONE）。空のパスの
要求として認可とルートを評価し、`connect_config` のあるルートなら終端して内部リスナーへ渡す（中身の要求の認可は、内部リスナーの側で
パスを見て行う）。Linkerd では断る。

基準（プロキシの本体。`src/proxy/h2.rs`）は、広告した接続の拡張 CONNECT を `ws_tunnel` へ渡し、HTTP/1.1 の Upgrade に直して中継する。

### もし広告したら（今は起きない。試験の中だけで有効にして観測）

| 見た所 | 結果 |
|---|---|
| パスだけの拒否の規則（`/admin*`） | 効く（403）。`:path` は認可に渡る |
| ルートの選択 | `:path` で選ぶ（合わなければ 404） |
| GET とパスで絞る拒否の規則 | **効かない**（メソッドが CONNECT に見える）。GET の要求は 403 |
| HTTP/1.1 の上流へ届くもの | `CONNECT /admin/ws HTTP/1.1`（Upgrade なし。WebSocket にならない） |

Envoy は、拡張 CONNECT をコーデックで GET + `Upgrade` に直してから認可とルートへ渡す（`ServerStreamImpl::decodeHeaders` →
`transformUpgradeRequestFromH2toH1`。2026-12-23 の main のソースで確かめた）。メッシュで WebSocket over HTTP/2 を中継する時は、メソッドを
CONNECT のままにせず、同じ形に直してから評価する。

## したこと

製品のコードは変えていない（無い不具合を直さない）。`src/mesh/h2.rs` に試験を足した:

- `b920_extended_connect_is_refused_before_routing`: 製品の入口（`serve`）で、0x8 を広告しない・拡張 CONNECT は PROTOCOL_ERROR・同じ
  接続の次の GET は 200・`RuntimeConfig::default()` で無効。
- `b920_what_an_advertised_extended_connect_would_do`: 上の表の観測。

## 確かめ

`M` = `full,mesh-istio,mesh-linkerd`。

| dev-check | 内容 | 結果 |
|---|---|---|
| 51401893225 | `test-lib` `M` `b920_` 20 回 | 緑（2 件 × 20） |
| 51402652254 | `test-lib` `M,epoll` `b920_ mesh::` 5 回 | 緑（251 件 × 5） |
| 51401899577 | clippy `M,epoll` 1.96.0 | 緑 |
| 51402645561 | 変異（`probe/b920-mut-advertise`: `serve` で広告を有効にする） | 赤。`b920_extended_connect_is_refused_before_routing` が `assert!(!r.connect_protocol)` で落ちた（`connect_protocol: true, results: [Ok(200), Ok(200), Ok(200)]`） |
| 51404419953 | `test-lib` `M,epoll` `b920_` 20 回 | 緑（2 件 × 20） |
| 51403681292 | `test-lib` `M` の全部（`no_default_features`） | 緑（2372 件） |
| 51404102578 | clippy `M` stable | 緑 |
| 51404427345 | clippy `M` 1.96.0 | 緑 |

確かめていないこと: 本物の istiod・Linkerd の下（kind）での動き。素の CONNECT の行は、コードの読みだけ。
