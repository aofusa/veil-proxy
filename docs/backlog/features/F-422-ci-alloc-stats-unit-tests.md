# F-422: 確保の回数を縛る単体（`alloc-stats`）を CI で回す

**状態: 未着手（2026-12-23 起票）**。優先度 P3（試験・CI）。

## 事実

確保の回数を縛る単体（`alloc-stats` の feature を足した時だけ働く断言。F-202 のハンドラの経路・B-936・B-948 の静的配信など）が、CI のどの組でも走らない（`.github` に `alloc-stats` が無い）。ホットパスの「確保を足さない」規則の退行を、手で流した時しか見つけられない。

## 案

nightly（`container-security-nightly.yml`）に `cargo test --lib --features full,alloc-stats` の段（確保の単体に絞るか、lib の全部）を足す。先に、いま在る `alloc-stats` の単体の一覧と所要を数える。

## 併せて

B-948 の独立の見直しの小さい物 4。
