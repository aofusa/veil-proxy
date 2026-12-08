# B-583: `watch` は `path` の最後の要素の付け替えしか見ない（途中のシンボリックリンクはリロードまで）

**状態: 未着手（2026-12-08。B-546 の作業で見つけた）**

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

## 関連

- B-522・B-546・F-272（`watch`）
