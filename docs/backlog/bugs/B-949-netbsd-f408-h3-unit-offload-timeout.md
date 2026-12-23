# B-949: NetBSD の lib の全部で、F-408 の第 2 段の単体 2 本が期限で落ちた（要確認）

**状態: 未着手（2026-12-23 起票）**。優先度 P3（BSD・試験。要確認）。

## 事実

NetBSD の lib の全部（`cargo test --lib`。g20 の nb17・p21 の木）の 2 回のうち 1 回で、F-408 の第 2 段の単体 2 本が 20 秒の期限で落ちた: `f408_h3_file_takes_its_turn_after_an_empty_drive`（「the read did not finish」= offload へ出したファイルの読みが終わらない）・`f408_h3_file_body_follows_the_credit`（「timed out」）。2 本は同時に落ち、ゲストの時計の飛びは無い。Linux 以外ではファイルの読みが全部 offload なので、共有の offload の枠が、ほかの試験（か、先に終わった試験が残した長い仕事）で塞がった見込み。FreeBSD は 2/2・単独の繰り返し（`f408_` ×10）は緑。

## 案

offload の枠を長く握る試験は何か（残した仕事が次の試験を待たせる形か）・製品で同じ形（長いブロッキングの仕事がファイルの読みを待たせる）が起きる条件・試験の側の直し（期限・枠の分け方）。

## 併せて

ログ = `other-os/round5/netbsd/nb17-libx2.log`
