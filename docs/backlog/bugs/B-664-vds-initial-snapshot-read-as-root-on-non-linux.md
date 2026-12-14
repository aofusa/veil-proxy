# B-664: Linux 以外では、降格の前に届いた VDS のスナップショットを root のまま適用する

**状態: 未着手（2026-12-14 起票。[B-657](B-657-vds-snapshot-reads-files-outside-landlock.md) の見直しで、Linux だけを直したときに分けた）**

## 事象

- root で起動して `drop_privileges_user`・`drop_privileges_group` で降格する構成では、VDS の最初のスナップショットの待ち
  （`initial_fetch_timeout_ms`）は特権の降格の前にある（`src/entry.rs` の `spawn_if_enabled` は `drop_privileges` より前）。
- Linux では B-657 の見直しで、適用する手伝いのスレッド（`veil-vds-files`）がスレッドごとのファイルの身元（`setfsuid`・`setfsgid`・
  スレッドだけの `setgroups`）を降格先にするので、待ちの間のスナップショットも降格先が読めるファイルしか読ませられない。
- FreeBSD・OpenBSD・NetBSD・macOS には、スレッドごとのファイルの身元が無い（資格はプロセスごと）。`take_drop_file_identity` は何もせず、
  待ちの間のスナップショットは root のまま適用される。制御プレーンは `mode = "memory"` の File のルートで、root だけが読めるファイルを
  読ませて配信させられる（降格の後のスナップショットは降格先として読む）。
- ほかの OS のサンドボックス（capability mode・unveil・Seatbelt）は全スレッドに掛かるが、掛けるのは降格とサンドボックスの後で、待ちの間は
  まだ無い。

## 影響

- Linux 以外で、root で起動して降格し、VDS の最初のスナップショットを待つ構成だけ。制御プレーン（またはそれになりすませる者）が、
  待ちの間に、root だけが読めるファイルの中身を配信させられる。

## 案（決めること）

- 降格する構成では、待ちの間に届いたスナップショットを適用せずに持っておき、降格の後に手伝いのスレッドが降格先として適用する
  （適用したら待ちの結果を「適用した」にする。待ちの間は ACK・NACK を送らない、または待ちの間だけ NACK する）。待ちの意味
  （「最初の設定で待ち受けを開く」）が変わらないように、降格の後・待ち受けを開く前に当てられるかを確かめる。
- macOS だけなら `pthread_setugid_np`（スレッドごとの uid・gid）で Linux と同じ形にできる。
- または、Linux 以外で降格する構成では、待ちの間のスナップショットを NACK して、待ちを期限まで続ける（待ちが役に立たなくなるので、
  起動時に警告する）。
- 試験: BSD の VM（`tools/qemu/`）で、root で起動して降格し、待ちの間に root の 0600 のファイルを memory のルートで指すスナップショットを
  送り、配信されないこと。
