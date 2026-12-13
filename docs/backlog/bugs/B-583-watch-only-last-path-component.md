# B-583: `watch` は `path` の最後の要素の付け替えしか見ない（途中のシンボリックリンクはリロードまで）

**状態: 修正済み（2026-12-08、fix/v0120-b582-static-followups）**

2026-12-08 起票。B-546 の作業で見つけた。

## 事象

- [B-546](B-546-watch-symlink-switch-without-reload-linux.md) で、`cache::watch` の inotify はルートの `path` の最後の段の
  **親ディレクトリ**に監視を付け（`src/cache/watch.rs` の `attach`。`path.parent()` に `Owner::Parent { root, name }`）、その名前の
  作成・移動（`IN_CREATE`・`IN_MOVED_TO`）で dirfd を開き直して世代を進める（`follow_root`）。
- それより上の段にシンボリックリンクがある（`path = "/srv/current/public"` で `current -> releases/2`）と、付け替えは `/srv` の中で
  起きる。監視が見ているのは `public` の親（`/srv/current`＝付け替える前のリリースのディレクトリ）なので、`current` の付け替えを
  捉えない。リロード（B-522 の開き直し）で初めて反映する（B-546 の「残り」。実行して確かめてはいない）。

## 案

- `path` の各段（シンボリックリンクの段）の親に監視を付け、どこが変わっても `follow_root` をやり直す。段の数だけ監視が増える。
- または、最後の段だけを見ること・上の段のリンクの付け替えにはリロードが要ることを `compression-cache.md`・`routing.md`
  （英日）に書く。

## 原因（2026-12-08 に確かめた）

- 起票の読みどおり。`attach` は `path.parent()` に `Owner::Parent` を付けるだけで、`inotify_add_watch` はパスのシンボリックリンクを
  たどってから付けるので、`/srv/current/public` の親の監視は `current` の先（付け替える前のリリースのディレクトリ）に付く。
  `current` の付け替えは `/srv` の中の名前の差し替えで、どの監視にも届かなかった（自己完結型 E2E で再現。下の「確かめたこと」）。
- 付け替えを追った後も、`reattach` は前の親の `Owner::Parent` を外さなかった（B-546 で、付け直しの間の通知を落とさないために
  外さないことにした）。最後の段のリンクだけを見ていた間は親が変わらないので問題にならなかったが、親が途中のリンクの先にあると、
  付け替えのたびに前のリリースのディレクトリの監視が残る。
- 先がまだ無いときの待つ場所（`pending_anchor`）も、最後の段のリンクしかたどらなかった（`current/public` で `current` の先が
  無いと、`read_link` が失敗して `current` のあるディレクトリを待ち、先〈`releases/42`〉が現れても通知が来ない）。

## 修正

`src/cache/watch.rs` の inotify の監視（Linux。監視のスレッドと設定の読み込みだけ）:

- `walk`（新設）: `path` をカーネルと同じ順で 1 段ずつたどる（段ごとに `symlink_metadata`、リンクなら `read_link` の先を残りの段の
  前に差し込む。リンクの後の `..` はリンクの先から 1 段上。リンクの先の中のリンクもたどり、合わせて 40 個〈カーネルの
  `MAXSYMLINKS`〉まで）。たどったリンク（リンクのあるディレクトリ〈シンボリックリンクを含まないパス〉・名前・最後の段か）と、
  たどれたところまでのパスを返す。
- `Owner::Link { root, name }`（新設）と `sync_links`: 最後の段でないリンクごとに、リンクのあるディレクトリへ監視を付ける。その名前が
  作られた・移されてきた（`IN_CREATE`・`IN_MOVED_TO`）ら `follow_root(.., Trigger::Switch)`（`Owner::Parent` と同じ開き直し）。
  最後の段は今までどおり、ディレクトリのルートは親の `Owner::Parent`、1 つのファイルのルートは親の `Owner::Dir` が見る（重ねて
  付けると 1 回の付け替えで 2 回開き直す）。B-621 の 2 回目（2026-12-13）で、1 つのファイルのルートはファイルのあるディレクトリの
  ルートとして見るように変えた（`sync_links` はそのディレクトリへのパスに、`Owner::Parent` はそのディレクトリの名前に付け、中身は
  `Owner::FileDir` がそのディレクトリだけを見て世代を増やす。ファイルの名前はたどらない）。
- 付け直し: `sync_links` は `attach`（起動・リロードの `watch_root` と、開き直しの後の `reattach`）と、`follow_root` の開き直さない
  枝（先を開けなかった・待っている間に戻った・溢れたときの確かめ。監視を付けられなかったルートは除く）で毎回呼び、今のたどり方に
  合わせて付け、要らなくなった `Owner::Link` を外す。`attach` は新しい親に `Owner::Parent` を付けた後で、そのルートの他の親の `Owner::Parent` を外す。どちらも
  付けてから外すので、同じディレクトリなら wd は変わらず、間に届いた通知を落とさない（B-546 の理由）。
- `pending_anchor` は `walk` でたどる（`current/public` の `current` の先が無ければ、その先を作るディレクトリ〈`releases`〉を待つ）。
  B-546 の待つ場所の決め方（先の祖先のうち、あるディレクトリの最も深いもの）は変えていない。
- `Inotify::add` は wd を返し、`remove_owners_at`（wd と持ち主で選ぶ）を足した。
- syscall は増えない（`statx`・`readlink`・`inotify_add_watch`・`inotify_rm_watch`。監視のスレッドは以前から `read_link`・
  `metadata` を使っていた）。seccomp の許可の表は変えていない。
- 文書（英日）: `compression-cache.md` の **Swapping `path`**・`routing.md` の「Symbolic Links in `path`」の「監視するのは最後の段
  だけ・上の段のリンクはリロード」を、途中のリンクも全部監視する（40 個まで）に書き換えた。`examples/config.toml` の
  `open_file_cache_watch` のコメントにも足した。
- ホットパス: 変えていない（監視のスレッドと設定の読み込みだけ）。監視は途中のリンクの数だけ増える（普通は 1〜2）。

## 確かめたこと（2026-12-08、aofish の WSL2〈Linux 6.6〉、debug ビルド）

修正前は B-582 まで直したビルド（このブランチの B-582 の時点）に、この試験のファイルだけを足したもの。

2026-12-09: B-582 の最初の直し方（ルートの表・猶予）は main へ入る前に取り下げた（B-621）。この直しは B-584 の直しの上に
置き直した（監視のスレッドの変更はそのまま。試験の補助の関数〈`follows_without_refusal` 等〉を B-582 の試験から移した）。
置き直した位置で下の自己完結型 E2E と単体を流し直した（結果は B-621 の確かめの表）。

| 試験 | 修正前 | 修正後 |
|---|---|---|
| 自己完結型 E2E `b583_watch_follows_a_switch_of_a_link_above_the_last_component`（`path = <tmp>/current/public`、`current -> releases/N`、どのリリースも大きさと更新時刻が同じ、`watch = true`、キャッシュの有無の両方。全プロトコルで、付け替えの後 403 を挟まずに新しい先へ・まだ無いリリースへの付け替えは警告 1 回で前の先のまま・別の場所で作って名前を移すと追う・その後のリロードは数え直さない〈`cached entries are dropped` が出ない〉） | 失敗（`not every protocol returned "release-2" within 20s`。`current` の付け替えに気づかない） | 通る |
| 同 `..._under_seccomp_and_landlock`（seccomp〈filter〉と Landlock の下） | 失敗（同じ） | 通る |
| 単体 `cache::watch::tests::walk_follows_every_symlink_component_like_the_kernel`（途中の段のリンク・最後の段のリンク・リンクの後の `..`・リンクの先がリンク〈絶対〉・先の中のリンク・先が無い〈`pending_anchor` も〉・循環〈40 で止まる〉） | （`walk` は無かった。`pending_anchor` の段は、以前の実装なら `current/public` の先が無いとき `releases` でなく `<tmp>` を返す） | 通る |
| 単体 `pending_anchor_is_the_deepest_existing_directory_on_the_way`（B-546） | 通る | 通る |

- `cargo test --test standalone_e2e --features full -- b583 b582 b584 b546 b522 b349 b348 b496`: 18 件通った（`b496` に当たる
  自己完結型 E2E は無い）。
- `cargo test --lib --features full -- watch:: resolve:: static_file:: compressed precompressed`: 56 件通った。
- `cargo clippy --all-targets --features full -- -D warnings`: 成功。

## 残り

- 監視を付けられないディレクトリ（読めない・消えた）にあるリンクの付け替えは、今までどおりリロードで反映する。
- 途中の段のディレクトリそのものを（リンクでなく）別のディレクトリへ差し替える（`/srv` を `mv` で入れ替える）のは見ない
  （最後の段の差し替えは `Owner::Parent` が見る）。
- FreeBSD・macOS・OpenBSD・NetBSD・Windows の監視は変えていない（kqueue・ReadDirectoryChangesW。最後の段の扱いも B-546 のまま）。

## 関連

- B-522・B-546・F-272（`watch`）・B-584
