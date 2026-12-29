# B-1383: `api` の feature が無い組では、`src/lib.rs` の rustdoc のリンクで doc が落ちる

**状態: 次の版（2026-12-29 起票）**。起票 2026-12-29。優先度 P4（文書）。

- 場所・領域: `src/lib.rs:6` の crate の説明の rustdoc のリンク

## 事実

`src/lib.rs:6` の `` [`api`] `` などのリンクは、`api` の feature が無い組（`full,mesh-istio,mesh-linkerd`）では解決できず、`-D warnings` の
doc が落ちる（dev-check 52472558400）。ci の docs ジョブの組では出ない。

## 直し方の案

`api` の無い組でも解決する書き方にする（`cfg_attr` で文を分ける、または `` `api` `` と書く）。

## 仕分け

次の版。理由 = 文書の生成の警告だけで、利用者と CI の門に影響しない。
