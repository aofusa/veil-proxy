# B-604: 静的配信で、探索の権限だけのディレクトリ（0711 等）の下のファイルが 404 になる経路がある

**状態: 修正済み（2026-12-09、[B-621](B-621-static-root-handles-owned-by-routes.md) で直した。途中の段を `O_PATH` で開く）**

2026-12-09 起票。B-594 の「残り」から分けた。コードの読み。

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

## 修正

- [B-621](B-621-static-root-handles-owned-by-routes.md) で、要求はルートのハンドル（設定の読み込みで開いたディレクトリの fd）の下
  だけを開くようになり、1 段ずつたどる経路（`src/cache/resolve.rs` の `RootDir::open_walk`。`openat2` の無いとき・`EXDEV`/`ELOOP`
  でルートの中の絶対のリンクを手掛かりにたどるとき）も同じ fd から始まる。Linux はその途中の段を
  `O_PATH | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` で開く（探索の権限だけで開ける。seccomp の許可は `openat` のまま）。最後の段は
  今までどおり読み取りで開く。
- BSD・macOS の途中の段は今までどおり読み取りで開く（`O_SEARCH`・`O_EXEC` は確かめていない）。
- ルート自身は今までどおり読み取りで開く（`O_RDONLY | O_DIRECTORY`）。Landlock の `READ_DIR` を開くスレッドの許可で確かめる
  ため（監視のスレッドが許可の外の付け替えに追わない。B-546）。読み取りの権限の無いディレクトリをルートにすると、読み込みで 1 回
  警告して 404 で応える（B-621）。

## 確かめたこと

| 試験 | 修正前（取り下げた方式の木 1c822568 に試験だけを足したビルド） | 修正後 |
|---|---|---|
| 単体 `cache::resolve::tests::search_only_directory_is_passed_through`（探索の権限だけの `home/user` の下のファイルを、`openat2` の経路と 1 段ずつたどる経路の両方で開く。試験は持ち主として動くので `0111`〈持ち主でない利用者から見た `0711` と同じ〉。root では飛ばす） | 失敗（同じ確かめを古い 1 段ずつの経路〈`open_beneath_force_fallback`〉で: `Permission denied (os error 13)`） | 通る |
| 自己完結型 E2E `b604_search_only_directory_below_a_root_is_served`（ルート `www` の下の探索の権限だけの `home/user`〈`0111`〉を通るファイルを、直接と、ルートの中を指す絶対のリンク `alias` 越し〈`EXDEV` で 1 段ずつたどる経路〉の両方で、全プロトコル・キャッシュの有無の両方。root では飛ばす） | 失敗（`caches=false: H1 /alias/index.html returned 404 "", want 200 "hello"`） | 通る |

- 最初は試験のディレクトリを `0711` にしていて、試験は持ち主として動くので持ち主の読み取りの権限で開け、修正前の木でも両方
  通った（試験の誤り）。`0111` に直して、修正前に落ちることを確かめ直した（2026-12-09、aofish の WSL2、debug ビルド、`--features full`）。

## 関連

- [B-594](B-594-nocache-static-reopen-by-name-after-containment-check.md)（「残り」）・B-432・B-582・B-583
