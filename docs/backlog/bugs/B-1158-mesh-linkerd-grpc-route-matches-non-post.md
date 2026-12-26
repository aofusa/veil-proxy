# B-1158: メッシュ（Linkerd）: GRPCRoute の `matches` の規則に、POST でない要求が当たる

**状態: 完了（2026-12-25）**。優先度 P4（安全性）。

- 場所・領域: メッシュ（`src/mesh/linkerd/discovery.rs` の `grpc_match`）

## 事実

`service: s, method: M` を許可する GRPCRoute に、`GET /s/M` も当たって上流へ届いた（`Deny` の `EgressNetwork` でも。inbound のルートの認可も同じ）。パスだけで
決めていたため。出どころ = B-1021・B-1145 の独立の見直し（直す 4）。

## 直し方（2026-12-25）

- `matches` の各条件に `:method` = `POST` を足す（gRPC の要求は必ず POST）。outbound・inbound の両方。`content-type` は見ない。
- 規則の優先順は変えない（足した条件は `grpc_precedence` が数えない）。
- `matches` の無い規則は、今までどおり全部のメソッドに当たる（linkerd2-proxy の `linkerd/http/route/src/lib.rs` の `find` も、条件の無い規則を
  メソッドに依らずに当てる）。`EgressNetwork` の `Deny` の既定のルートもこの形で、POST でない要求も拒否される。

試験: `failure_tests.rs` の `b1158_`。
