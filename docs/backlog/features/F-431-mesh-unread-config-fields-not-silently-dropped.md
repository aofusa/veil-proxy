# F-431: メッシュ: 知っている型の中の読まない欄を黙って捨てない仕組み

**状態: 実装中（Istio の側〈U4-0〜U4-3e・M29・M30・B-1306〉は入った。読めない安全上の設定は、置かれた所だけで断る。残りは U5 = Linkerd〈B-1026・B-1272〉。2026-12-28）**。優先度 P1（安全性・仕組み）。

- 場所・領域: メッシュ

## 内容

メッシュ: **知っている型の中の、読まない欄を黙って捨てない仕組み**。`xds/proto.rs`・`linkerd/proto.rs` は使う欄だけの手書きで、prost は定義に無い欄と oneof の未知の枝を黙って捨てる（F-220・F-222 の決め「変換できない規則を含むポリシーは…」を、欄の単位で満たしていない）。案 = 受けた `Any` を読んだ後に `encoded_len()` と元のバイト数を比べて「読まない欄が在る」を検出（偽の当たりをフィクスチャで先に数える）。安全に関わる型（RBAC・JWT・TLS のコンテキスト・`RouteMatch`・`VirtualHost`・Linkerd の policy）は NACK、ほかは資源の名前つきの警告 1 回。oneof の `None` を「何にでも一致」に倒す所は `Err`。制御のスレッドだけ = 要求の経路に費用なし。所有者の判断の基準 3（解釈できない安全上の設定を、黙って素通しにしない）。出どころ = 点検 A2（2026-12-24。コードの読み。動かして確かめていない）

一覧に足す物: `RedirectAction` の `regex_rewrite` は欄の定義が無く、黙って捨てる（書き換えの無いリダイレクトになる）。

一覧に足す物（2026-12-25。B-1021・B-1145 の作業と見直しから）:

- Linkerd の outbound の backendRef の `RequestHeaderModifier`・`ResponseHeaderModifier`・`RequestRedirect`（HTTP）と `RequestHeaderModifier`（gRPC）・GRPCRoute の規則の `RequestHeaderModifier`（outbound・inbound）・inbound の HTTP の種類の読めないフィルタを黙って無視する。
- 知らない一致の条件（ヘッダの `value` が無い・読めないメソッド・種類の無いパス）は、条件を落として広く一致する（`route_match`・`grpc_match`）。

## 設計（2026-12-27）

- 見つけ方 = derive マクロの表 + ワイヤの走査 1 回。欄ごとに 断る・警告・無視（理由必須）。
- 単位 U1〜U5 を v0.12.0。
- U4 の前提 = B-1111・`headers_with_underscores_action` の 1 欄・Gateway と waypoint の控え。
