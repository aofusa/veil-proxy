# B-604: 静的配信で、探索の権限だけのディレクトリ（0711 等）の下のファイルが 404 になる経路がある

**状態: 未着手（2026-12-09。B-594 の「残り」から分けた。コードの読み）**

## 事象

- 静的配信のファイルを、正規化したルートから 1 段ずつ開く経路（`src/cache/resolve.rs` の `open_beneath_no_symlinks`）は、
  出発点のディレクトリと途中の段を、読み取りで開く:
  - 出発点: `OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY)`
  - 途中の段: `openat(cur, name, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_DIRECTORY)`
- 読み取りの権限が無く探索の権限だけがあるディレクトリ（`0711`・`d--x--x--x`。利用者ごとの公開ディレクトリなどで使う形）は
  `O_RDONLY` では開けない（`EACCES`）ので、その下のファイルは、ファイル自身が読めても 404 になる。
- 当たる経路: 登録済みの dirfd のルートに無いルート（起動・リロードの後に現れたルート、`cache` の無いビルド）の解決。
  `cache` のあるビルドは B-432 から、`cache` の無いビルドは B-594 から（それまでは名前で開けていた）。
- 当たらない経路: 登録済みの dirfd のルートの下は `openat2`（`RESOLVE_BENEATH`）が探索の権限だけで途中の段を解決する
  （ルート自身は読み取りの権限が要る。`ROOT_OPEN_FLAGS = O_RDONLY | O_DIRECTORY | O_CLOEXEC`）。

## 影響

- nginx・Apache は探索の権限だけで途中の段を通れるので、移行した構成で一部のファイルだけが 404 になる。ログには
  ファイルが無いときと同じ 404 しか残らない（権限が原因だと分からない）。
- 封じ込め（ルートの外へ出ない）には影響しない。開けないだけ。

## 案

- Linux: 途中の段（と出発点）を `O_PATH | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` で開く。`O_PATH` の fd は探索の権限だけで
  開け、`openat` の起点・`fstat` に使える（読み取りには使えないので、最後の段だけは今のまま開く）。seccomp の許可は
  `openat` のままで足りる（フラグは見ていないことを確かめる）。
- BSD・macOS: 探索だけで開くフラグ（`O_SEARCH`・`O_EXEC`）が各 OS・版に在るかを確かめる（確かめていない）。FreeBSD の
  capability mode の下では dirfd の権利（`CAP_LOOKUP`）も確かめる。無い OS は今のままにして、文書に書く。
- 登録済みのルート自身（`ROOT_OPEN_FLAGS`）も同じ形にできるかを確かめる（`openat2` の起点は `O_PATH` でよい。ルートの
  監視・一覧に読み取りが要る箇所が無いか）。
- 試験: 自己完結型 E2E で `0711` のディレクトリの下の `0644` のファイルが、登録済みのルート・後から現れたルート・
  `cache` の無いビルドのどれでも 200 になること。root で走ると権限が効かないので、root のときは飛ばす。

## 関連

- [B-594](B-594-nocache-static-reopen-by-name-after-containment-check.md)（「残り」）・B-432・B-582・B-583
