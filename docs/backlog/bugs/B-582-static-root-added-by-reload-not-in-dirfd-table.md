# B-582: リロードで足した File のルートは Linux の dirfd の表に入らず、`path` のシンボリックリンクを付け替えると次のリロードまで 403 になる

**状態: 修正済み（2026-12-08、fix/v0120-b582-static-followups）**

2026-12-08 起票。B-546 の作業で見つけた。

## 事象

- Linux の静的配信は、起動時に開いたルートの dirfd（`src/cache/resolve.rs:667` の `LINUX_ROOTS: OnceLock<Vec<LinuxRoot>>`）に
  対する `openat2(RESOLVE_BENEATH)` で開く。`register_static_roots` は `LINUX_ROOTS.set(dirs)` で、2 回目以降は無視される
  （`:733`。コメントも「複数回呼ばれても 2 回目以降は無視される」）。リロードは登録済みのルートの dirfd を開き直すだけ
  （`reopen_replaced`）で、表は作り直さない。
- そのため、リロードで足したルートは表に無く、名前で開く経路を通る。この経路は、最後のリロードで解決した `path` の正規化した
  パス（`canonical_base`）で封じ込めを検査するので、`path` のシンボリックリンクを付け替えると、正規化したパスが新しい先で基準の
  外になり、次のリロードまでリンクの下の要求が 403 になる（[B-546](B-546-watch-symlink-switch-without-reload-linux.md) の
  「OS ごとの動き」・`b546_watch_on_a_route_added_by_reload_needs_a_reload` で確かめた。B-522 も参照）。
- macOS・OpenBSD・NetBSD・Windows は全部のルートがこの名前で開く経路なので、すべてのルートが同じ動きになる（B-546 の
  記録。実行して確かめていない）。

## 案

- リロードで足したルートの dirfd を開いて表に足す。表は `OnceLock` なので、`Mutex`/ArcSwap の表に替える（要求ごとの検索は
  ホットパスなので、読み取りにロックを足さない設計が要る）。
- または、起動時に決まるルートだけが付け替えに追従すること・リロードで足したルートは付け替えの後にリロードが要ることを
  `docs/guide/compression-cache.md`（英日）に書く（B-546 は OS ごとの動きとして書いている）。

## 原因（2026-12-08 に確かめた）

- 起票の読みどおり。`LINUX_ROOTS` は `OnceLock` で、起動時の `register` だけが作り、リロード（`set_configured_roots` →
  `reopen_replaced`）は表にあるルートの dirfd を開き直すだけだった。
  - リロードで足したルートは表に無いので、HTTP/1.1・HTTP/2・HTTP/3 とも名前で開く経路（canonicalize と、最後の読み込みで解決した
    `canonical_base` での封じ込めの検査）を通った。リンクを付け替えると、正規化したパスが新しい先になって `canonical_base` の外に
    なり、次のリロードまで全プロトコルが 403 を返した（`watch` の有無を問わない。監視はエントリを作り直させるだけで、開き直す
    dirfd が無い）。
  - 同じ理由で、リロードで外したルートは表に残り続けた。HTTP/1.1 はルートを問わず、パスが前方一致した最も深い表のルートの dirfd で
    開く（`open_cached_for_request`・`open_beneath_for_request`）ので、外した入れ子のルート（`site/b`）の下は、外側のルート
    （`site`）の要求でも外したルートの dirfd（外した後は開き直さない）から開いた。`site/b` を別のディレクトリに差し替えると、
    HTTP/1.1 だけ前のディレクトリ（`mv` で移した先。`site` の外へ移せば `site` の外）の中身を返した。

## 修正

- `src/cache/resolve.rs`（Linux だけ。FreeBSD・macOS・他の BSD・Windows は変えない）:
  - `LINUX_ROOTS` を `AtomicPtr<Table>` にした。`Table` は dirfd を開いたルート（`roots`。深い順の `&'static LinuxRoot`）と、
    登録されていないルート（`holes`。B-431 の集合。Linux の `UNREGISTERED_ROOTS`・`HAS_UNREGISTERED_ROOTS` をここへ移した。FreeBSD は
    今までどおり）を持つ。要求の経路は `table()`（`Acquire` の読み取り 1 回。以前の `OnceLock::get` と同じ）で両方を同じ値から
    読む。表も `LinuxRoot` も `Box::leak` したもので解放せず、dirfd も閉じない（不変条件を `LINUX_ROOTS` のコメントに書いた）。
  - `update`（`reopen_replaced` を置き換えた。起動の `register` も同じ関数）: 開き直しの排他（`REOPEN`。中身を `Registry` にした）を
    握って、設定の File のルートの表を作る。
    - 今の表にあるルートは開き直す（B-522。開けなければ前の dirfd のまま残して警告。以前と同じ）。
    - 前に開いて表から外したルート（`Registry::known`）は、開き直して今のパスの先にしてから入れる（開けなければ入れない）。
    - 初めてのルートは `ROOT_OPEN_FLAGS` で開いて入れる（起動時と同じ info の行）。開けないルートは表に入れず、起動時と同じ警告
      （`ENOTDIR` は debug）を出して `holes` に入れる（名前で開く）。
    - 前の設定のルート（表にあった・開けなかった）で今の設定に無いものは、猶予（`RETIRED_GRACE`、60 秒）の間 `holes` に残す
      （`Registry::retired`。前に外して期限の残るルートの期限は延ばさない。設定に戻したルートは一覧から外れ、開ければ表に戻る）。
      時間で決めるのは、名前で開く経路は dirfd より遅く、次のリロードは来ないかもしれないから（コメントに書いた）。
    - 深い順（同じ深さはパスの順）に並べ、`holes` は並べ替えて、今の表と違えば `Release` の書き込み 1 回で公開する（同じ中身を前に
      公開していればその表を使い回す。`publish`）。表のルートの集合が変わったか、`holes` が変わって空でなければ `true` を返し、
      リロードは静的配信のキャッシュを捨てる（足した内側のルートの要求に外側の dirfd で開いたエントリを使わせない・外したルートの
      dirfd で開いたエントリを残さない）。
    - 残す量: `LinuxRoot` と dirfd はこれまでに開けたルートのパスごとに 1 つ、表は公開した違う中身ごとに 1 つ。
  - 期限切れ: 猶予の一覧があれば、`update` が期限切れを片付けるスレッド（`veil-root-grace`。`sweep`）を 1 本起こす。一番早い期限まで
    `REOPEN` を握らずに眠り、握ってから期限の過ぎたものを一覧から外し、今の表のルートと今の一覧で表を作り直して公開する（眠る間に
    別のリロードが一覧と表を書き換えても、起きてから今のもので作り直す）。一覧が空になれば終わる（ライブラリとして組み込んでも
    残らない）。ファイルを使わないので Landlock を自分に掛ける（リロードのスレッドは Landlock の外）。期限切れでは静的配信の
    キャッシュを捨てない（下の「封じ込め」）。要求の経路は時計を読まない。
  - 監視の開き直し（`reopen_root`）は、排他を握ってから今の表を引く（リロードで足したルートも開き直せる）。
  - 試験用に `set_grace_for_test`・`expire_for_test`・`table_for_test`・`retired_for_test`（`cfg(test)`）。
- 監視（`src/cache/watch.rs`）は変えていない。リロードで足したルートは、設定の読み込み（`watch::register`）が監視を付け、
  付け替えの通知で `reopen_static_root` を呼ぶ。以前はそこで表に無くて `None`（エントリを作り直すだけ）だったのが、開き直しになった。
- 試験の一時ディレクトリを使う単体試験の説明（`src/cache/static_file.rs` の `register_test_roots`）と B-431 のコメント
  （`resolve.rs`・`config/loaded.rs`）を今の動きに合わせた。
- 文書（英日）: `compression-cache.md` の **Swapping `path`**・`routing.md` の「Symbolic Links in `path`」から「リロードで足した
  ルートは付け替えると次のリロードまで 403」を消し、FreeBSD のリロードで足したルートだけが名前で開くと書いた。`examples/config.toml`
  の `open_file_cache_watch` のコメントにも足した。`security.md` の Landlock のスレッドの表に、猶予を片付けるスレッド（中）を足した。
- ホットパス: 表の読み取りは `Acquire` の読み取り 1 回のまま（`OnceLock::get` と同じ）。表の要素が `LinuxRoot` の値から参照に
  なり、表を前から見るときに要素ごとに参照を 1 回たどる。登録されていないルートの確かめは、以前の原子変数（`HAS_UNREGISTERED_ROOTS`）の
  読み取りの代わりに、読んだ表の `holes` の長さを見る。確保・syscall・ロック・時計の読み取りは増えない。猶予の間だけ、外したルートの
  下の要求が canonicalize の経路（offload で `realpath` と 1 段ずつの open）になる。

### 封じ込め（差し替えの間・外した後・足し直したとき）

- 1 回の open は、表を 1 回読んで選んだ 1 つの `LinuxRoot` の dirfd に対する `openat2(RESOLVE_BENEATH)` で、そのルートの中に
  封じ込める。表も `LinuxRoot` も解放せず dirfd も閉じないので、差し替えと重なった要求が前の表から選んだルートの dirfd を使っても、
  閉じた番号や別のファイルを指す番号にはならない。
- パスで開く経路（HTTP/1.1 の open・`open_beneath_for_request`・`open_cached_for_request`）は、ルートを選ぶことと、選んだルートと
  パスの間に登録されていないルートがあるかの判定を、同じ 1 つの表から行う（`any_root`）。表と集合を別々に公開すると、差し替えを
  またいだ要求（表を読んでから集合を読むまでの間に公開が入る）が、外したルートを「新しい表に無く、前の集合にも無い」、足したルートを
  「前の表に無く、新しい集合にも無い」と見て、外側のルートの dirfd で開き得るので、1 つの値にした。
- 新しい要求を運ぶ設定（`CURRENT_CONFIG`）は、`set_configured_roots`（表の公開）の後に公開するので、新しい設定で振り分けた要求は
  必ず新しい表を見る。
- 前の設定で振り分けた要求が新しい表を見るとき:
  - 足したルート（新しい表にだけある）: そのルートの下のパスは、前の設定の外側のルートの要求でも足したルートに封じ込める（厳しく
    なるだけ）。前の設定で開けなかったルート（前の表の `holes`）が開けるようになったときも、前の表では外側の dirfd で開かず、新しい
    表ではそのルートの dirfd で開く。
  - 外したルート: 新しい表では猶予の間 `holes` に入る（前の表ではそのルートの dirfd がある）。HTTP/1.1 はどちらの表を読んでも外側の
    ルートの dirfd では開かず、新しい表なら canonicalize の経路へ回り、要求のルート（外したルート）の `canonical_base` で判定する
    （外したルートの外を指すリンクは 403）。HTTP/2・HTTP/3 はルートを指定して開く（`open_beneath_in_root`・`open_cached_in_root`）
    ので、新しい表に無いと `None` → `FastOutcome::Unavailable` → 同じ canonicalize の経路。どちらも外したルートの中のまま。
- 新しい設定で外側のルートへ振り分けた要求が、猶予の間に外したルートの下を開くとき: HTTP/1.1 は canonicalize の経路で外側の
  ルートの基準に照らして今のファイルを返す（試験 (c) はこの経路を通る）。HTTP/2・HTTP/3 は外側の dirfd で開いて返すが、共有の
  キャッシュへは入れない（`is_strictest_root` が `holes` も見る。キャッシュに当たる側の漏れは
  [B-595](B-595-outer-route-entry-shared-under-unregistered-inner-root.md)。入れると、前の設定で外したルートへ振り分けた要求が
  ヒットし、生のパスのエントリは `sendfile_base_contains` を通るので、外したルートの外のファイルを返し得た）。
- キャッシュに残っていたエントリ: 表のルートの集合が変わるリロードは静的配信のキャッシュを捨てる（`update` が `true`）。猶予の間に
  外したルートの下で入るのは、canonicalize の経路で開いたもの（正規化したパスを持ち、ヒットのたびに要求のルートの基準で判定する）
  だけ。
- 期限切れの後: 外したルートの下は、外側のルート（あれば）の dirfd から今のファイルを開き、共有もする（新しい設定では、そのパスは
  外側のルートの下）。期限切れは判定を緩めるだけで、猶予の間に入れたエントリはどれもヒットのたびに要求のルートの基準で判定される
  ので、キャッシュは捨てない（捨てなくても、使えなくなるエントリも、使ってはいけなくなるエントリも無い）。前の設定の要求が、表を
  差し替えてから 60 秒を超えて open に至ることは見込まない（振り分けから open までは上流もクライアントも待たない）。
- 以前（この修正の前）は外したルートの dirfd を使い続け、外した後に移したディレクトリ（外側のルートの外へ移しても）の中身を返した。
- 足し直したとき: 外したときの dirfd を、公開する前に今のパスの先へ開き直す（`dup3` で同じ番号のまま）。開き直せなければ表に
  入れない（`holes`。名前で開く）。どちらでも猶予の一覧からは外れる。前の表を持つ要求がその番号を使っても、開くのはそのルートの
  今のパスの先の中。

## 確かめたこと（2026-12-08・09、aofish の WSL2〈Linux 6.6〉、debug ビルド）

修正前は c010abca に試験だけを足したビルド（(a)・(b)・(d) は「足したリロードが dirfd を開いた」ログの確かめを外して、動きで比べた）。

| 試験（自己完結型 E2E、`tests/standalone/static_root_reload_tests.rs`） | 修正前 | 修正後 |
|---|---|---|
| (a) `b582_route_added_by_reload_follows_a_switch_on_the_next_reload`（`watch` 無し、キャッシュの有無の両方。付け替えの後 2 秒は前の先を返し、次のリロードで新しい先。2 回付け替える） | 失敗（付け替えの直後に `H1 returned 403 ""`） | 通る |
| (b) `b582_watch_follows_a_switch_of_a_route_added_by_reload`（`watch = true`。付け替えの後、全プロトコルが前の先か新しい先を 200 で返しながら新しい先へ） | 失敗（`H1 returned 403 ""`） | 通る |
| (c) `b582_outer_root_sees_current_files_after_a_nested_root_is_removed`（内側 `site/b` のルートをリロードで外し、`site/b` を別のディレクトリに差し替える） | 失敗（`H1 returned 200 "inner-1", want 200 "inner-2"`。HTTP/2・HTTP/3 は通っていた） | 通る |
| (d) `b582_routes_added_and_removed_by_reload_under_seccomp_and_landlock`（(a)・(b)・(c) を seccomp〈filter〉と Landlock の下で） | 失敗（(a) の段で `H1 returned 403 ""`） | 通る |
| `b522_symlink_switch_is_followed_on_reload_for_a_route_added_by_reload`（Linux はリロードで足したルートもリロードまで前の先を 200 で返し、付け替えごとに開き直すことまで確かめるようにした） | — | 通る |

| 試験（単体、`src/cache/resolve.rs`。静的ルートの表はプロセスに 1 つなので、どちらも自分を子プロセスとして起動して走る） | 修正前 | 修正後 |
|---|---|---|
| `b582_removed_nested_root_stays_unregistered_for_the_grace_period`（入れ子の内側のルートをリロードで外すと、猶予の間は登録されていないルート〈表は外側だけ、`holes` に内側〉で、内側の下の外を指すリンクを外側の dirfd で開かず〈`open_beneath_for_request`・`open_cached_for_request` が `None`〉共有もしない〈`is_strictest_root` が `false`〉。足し直すと表に戻って猶予の一覧から外れ、もう一度外して期限を過ぎたことにする〈`expire_for_test`、眠らない〉と外側の dirfd で開く。同じ設定のリロードは `false`） | 失敗（猶予の前の B-582 に、公開の関数だけで同じ確かめをする試験を足したビルド: `right after the reload that removed the inner root, the path below it was resolved through the outer dirfd`） | 通る |
| `b582_grace_period_ends_by_itself_and_keeps_later_reloads`（猶予を 1.5 秒にして、外したルートを残したまま別のリロードで別のルートを足し直す。片付けるスレッドが期限で一覧を空にして表を作り直し、終わる〈`sweeping` が `false`〉。その後のリロードでまた起きる） | — | 通る |

- 置き換えた試験: `b546_watch_on_a_route_added_by_reload_needs_a_reload`（付け替えの後は 403 を期待していた）。
- どのリリースも大きさと更新時刻を揃えた（`same_mtime`。(c) の差し替える前後の `index.html` も）。
- `cargo test --test standalone_e2e --features full -- b582 b584 b546 b522 b349 b348 b496`: 16 件通った（`b496` に当たる自己完結型
  E2E は無い）。
- `cargo test --lib --features full -- resolve:: static_file:: watch:: compressed precompressed`: 55 件通った。
- `cargo clippy --all-targets --features full -- -D warnings`: 成功。
- 2026-12-09（猶予を入れた後）: `cargo test --lib --features full -- resolve:: static_file:: b582` が 32 件、
  `cargo test --test standalone_e2e --features full -- b595 b582 b431` が 6 件通った。

## 残り

- 前の設定で外したルートへ振り分けた要求が、表を差し替えてから `RETIRED_GRACE`（60 秒）を超えて open に至ると、外側のルートの
  dirfd で開く（見込まない。上の「封じ込め」）。
- 期限切れを片付けるスレッドを作れないとき（警告を出す）は、外したルートの下は次の設定の読み込みまで canonicalize の経路で開く
  （遅くなるだけ）。
- dirfd と `LinuxRoot` は、外したルートの分も閉じずに残る（パスごとに 1 つ。足し直せば使い回す）。別のパスのルートを足しては外す
  リロードを繰り返すと、その数だけ fd が増える。表も公開した違う中身ごとに 1 つ残る（猶予の始まりと終わりで増え得るが、同じ中身に
  戻れば使い回す）。
- FreeBSD のリロードで足したルートは今までどおり名前で開く（capability mode の後は新しいルートを開けない。B-547）。macOS・OpenBSD・
  NetBSD・Windows は全部のルートが名前で開く経路のまま。

## 関連

- B-522・B-546・B-547（FreeBSD）・F-153（dirfd）・B-305・B-321・B-431
