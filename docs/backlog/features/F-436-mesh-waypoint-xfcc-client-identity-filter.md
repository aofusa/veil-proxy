# F-436: メッシュ: waypoint の `xfcc_client_identity` フィルタに対応する

**状態: 次の版（2026-12-28 起票）**。起票 2026-12-28。優先度 P4（機能）。

- 場所・領域: メッシュ

## 事実

（M30 の票の案）waypoint の XFCC の注釈を付けると istiod が `istio.waypoint.xfcc_client_identity`（`header_mutation`）を足し、veil は知らないフィルタとして鎖を閉じる（既定では足さない）。対応の追加 = 次の版

## 仕分け

次の版。理由 = 新しい機能。
