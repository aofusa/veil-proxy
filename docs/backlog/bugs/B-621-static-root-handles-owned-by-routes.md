# B-621: 静的配信の要求を、ルートが持つディレクトリのハンドルの下だけで開く（ルートの表・パスでルートを選ぶこと・名前で開き直す経路をやめる）

**状態: 修正済み（2026-12-09）**

**優先度: P2**

2026-12-09 起票。B-582・B-594・B-595 の最初の方式（読み込みごとに作り直すルートの表と、開けないルートの「穴」、外したルートの猶予）の
レビューで、同じ形の漏れが方式そのものから続けて見つかったので、方式を替えて直した。最初の方式は main に入る前に取り下げた。
B-582・B-594・B-595・B-604 はこのチケットで直した。

## 経緯（取り下げた最初の方式で見つかったこと）

最初の方式（取り下げた木 1c822568）は、Linux の dirfd の表（`LINUX_ROOTS`）を設定の読み込みごとに作り直し、要求のパスから深い順の
前方一致でルートを選び、表に無いルート（開けなかった・外した）を「穴」として持って、外したルートは 60 秒の猶予の間だけ穴に残した。
レビューで次が確かめられた（C は確かめた指摘、N は読みの指摘。番号は作業の記録の番号）。

- C1・C4: 本文を待っている要求（HTTP/1.1 の読み捨て・HTTP/3 の溜める経路）が猶予より長く止まると、外したルートの要求が外側の
  ルートの dirfd で開き、内側のルートの外を指すリンクの先を返した（猶予は時間で決まり、要求の長さは決まらない）。
- C2: 外側のルートの要求が、内側のルートを足すリロードの前に「共有してよい」と判定したエントリを、リロードがキャッシュを捨てた
  後に入れると、内側のルートの要求がそのエントリに当たった（キーはパスだけで、どのルートの dirfd で開いたかを持たない）。
- C3: 索引（`docs/` → `docs/index.html`）と事前圧縮の兄弟（`app.js.br`）は、最初の段で得た実体のパスから組み立て直し、そのパスを
  含むルートを表から選び直した（開けない内側のルートは穴で、外側のルートの dirfd で開いた）。レビューの読みの指摘で、このチケットの
  E2E（T3）の形では取り下げた木でも漏れなかった（「確かめたこと」）。
- C5: 設定から外したルート（正規化したルートの一覧に無い）の要求は、確かめた正規化したパスを名前で開いた（途中の段をルートの外への
  リンクへ入れ替えると外を開いた。B-594 と同じ形）。
- C6: 1 つのファイルのルートは常に穴になり、HTTP/2・HTTP/3 の静的配信のミスのたびに穴の一覧を前方一致で見た。
- N4（並行するリロード）・N6（リロードが監視を付け直さない）・N12（どのジョブもコンパイルしない試験）・N15（消して作り直した
  ファイルが inode を受け継ぐ）は、このチケットの外（B-622・N6 は下の「リロードが監視を付け直す」〈このチケットの 2 つ目のコミット〉・B-625・B-624）。

どれも「ルートをパスで選ぶ」「名前で開き直す」「時間で外す」のどれかから来ていたので、3 つとも無くした。

## 修正

### 形

- `src/cache/root.rs`（新規。`cache` の feature の有無によらずコンパイルする）:
  - `StaticRoot`: 開いたディレクトリ 1 つ（`resolve::RootDir`。fd・装置と inode・開いたときの正規化したパス）と、プロセスで一意の
    id を持つ不変の値。1 つのファイルのルートは、正規化したファイルの親を開き、名前を持つ。落とすと fd を閉じ、id を捨てた id の
    積み（ロックの無いスタック）に積む（掃除はしない）。
  - `RootSlot`: 設定の `path`・種類（ディレクトリかファイルか）・版（`AtomicU64`）・最新のハンドル（`ArcSwapOption<StaticRoot>`）。
    `Backend::SendFile` の 7 番目の値（以前の `canonical_base`）が `RootBinding { slot, pinned }` になった。
  - 付け替え（`RootSlot::follow`。リロードの読み込みと監視のスレッドから）: 設定の `path` を開き直し、別のディレクトリなら新しい
    ハンドルを置いて（`ArcSwap` の書き込み）、版を上げ（`Release`）、前のハンドルの id のエントリを掃く。開けなければ前のハンドルの
    まま。info の `static files: static root ... now refers to ...; new requests are served from there` を 1 回出す。
  - 登録簿（`slot_for_load`）: 同じ `path` で同じディレクトリを指すスロットは読み込みをまたいで使い回す（id が変わらないので
    キャッシュは温かいまま）。指す先が変わっていれば新しいスロット（上の info）。開けないパスは開いていないスロット（warn の
    `static files: cannot open static root ...; requests to it get 404 until it can be opened` を 1 回）。リロードの後
    （`after_store`）、その読み込みで使わなかったスロットのハンドルを退かせ、捨てた id のエントリを掃く。
- ワーカーのルートの表（`upstream::WORKER_ROUTES`、`for_worker`）は、作るときにハンドルとスロットの版を写す（`RootBinding::pin`）。
  要求は `Rc<RouteTarget>` からハンドルを借り、スロットの版を 1 回読む（`Acquire`）。版が違う（付け替えがあった。まれ）ときだけ
  冷たい経路で最新のハンドルを取り、そのワーカーの表からこのスロットのルートを外す（次の要求が作り直す）。
  `RouteMatch::Owned`（トラフィック制御が要求ごとに作る `Backend`）は、写していないのでスロットから `load_full` で読む（その経路は
  もともと要求ごとに `Arc` を複製する）。要求の経路にロックは無い。
- 開いていないルート（まだ無い・読めない）: 要求はスロットにハンドルが無ければ offload で 1 回開いてみて（`open_lazily`）、開けた
  ハンドルをスロットへ置く（info の `static files: opened static root ...` を 1 回）。開けなければ 404。ほかのルートのハンドルは
  借りない。
- 処理中の要求は、自分の `Rc<RouteTarget>`（HTTP/3 は溜める経路の `BufferedReq.routed`）・offload に渡した `Arc` を通じて前の
  ハンドルを持ち続け、前のディレクトリで最後まで応える。前のディレクトリは、それを持つワーカーの表・要求・offload の仕事が無く
  なった時点で閉じる。残るディレクトリの数はワーカーの数 × ルートの数で抑えられ、付け替えの回数では増えない。`dup3` で同じ fd の
  指す先を変えることはしない（1 つの要求が 2 つのディレクトリを見ない）。

### 開く

- `RootDir::open_file(rel)`（`src/cache/resolve.rs`）が封じ込めの唯一の入口。`rel` は要求の名前（ルートの下の相対の名前）で、
  絶対パスへ組み直さない。`check_rel` が `..`・`.`・空・絶対の段を断る（どの OS でも。`openat2` に渡す前にも）。
  - Linux: `openat2(fd, rel, RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS)`。使えなければ（`ENOSYS`・`EPERM`）1 段ずつ。`EXDEV`・`ELOOP`
    （ルートの中を指す絶対のリンク。B-89）は、開いたときの正規化したルートのパスを手掛かりに、同じ fd から 1 段ずつたどり直す
    （手掛かりがルートの外なら断る。名前では開かない）。ワーカーの上では `RESOLVE_CACHED` を足す（F-304。今までどおり）。
  - FreeBSD: `openat(fd, rel, O_RESOLVE_BENEATH)`。`ENOTCAPABLE` は capability mode の外だけ 1 段ずつたどり直す。
  - macOS・OpenBSD・NetBSD: fd から 1 段ずつ `openat(O_NOFOLLOW)`。
  - 1 段ずつのとき、途中の段は Linux は `O_PATH`（探索の権限だけで開ける。B-604）、ほかの OS は読み取り。最後の段は `O_NONBLOCK`
    で開いて外す。
  - Windows: 開いたときの正規化したルートの下にあることを確かめてから名前で開く（以前と同じ。確かめてから開くまでの間の入れ替えは
    防げない。B-623）。
- 索引（`rel/index.html`）・事前圧縮の兄弟（`rel.br`）・B-349 の版の読み直し・`cache` の無いビルドの open も、同じハンドルの下の
  `rel`。`CachedFileInfo` は通常のファイルなら開いた fd を必ず持ち、HTTP/1.1 は名前で開き直さずにその fd で送る
  （`runtime::io::OpenOptions` の静的配信の分岐・`open_canonical`・`CANONICAL_ROOTS`・`sendfile_base_contains`・`RouteContainment`・
  `is_strictest_root`・`LINUX_ROOTS` は無くなった）。
- `Content-Type` は要求の名前から決める（以前はリンクの先の名前から）。

### キャッシュ

- open_file_cache・静的コンテンツキャッシュ・圧縮結果のキャッシュ・事前圧縮の兄弟の表のキーは、ハンドルの id（8 バイト）と `rel`
  （`At::with_key` がスタックの 256 バイトの領域に組む。長いものだけヒープ）。別のハンドルを通る要求にはエントリを見せない。
- 捨てたハンドル（付け替えた前のハンドル・使わなくなったスロットのハンドル）の id のエントリは、監視のスレッドとリロードのスレッド
  だけが掃く（ワーカーの上の Drop は id を積むだけ）。

### FreeBSD の capability mode

- 起動時のディレクトリの表（`security::capsicum::STATIC_DIRS`）は、capability mode に入った後に開くルートの起点としてだけ使う。
  リロードで足したルートは、それを含む起動時のディレクトリの下に `O_RESOLVE_BENEATH` で開く（`open_dir_below_startup_root`）。
  含まなければ開かない（リロードの検査が断るのは今までどおり。F-178）。

### 文書

- `docs/guide/routing.md`（英日）の「Symbolic Links in `path`」・事前圧縮の兄弟、`compression-cache.md`（英日）のキャッシュのキーと
  **Swapping `path`**、`security.md`（英日）の `openat2` の注、`configuration.md`・`features.md`（英日）の OpenFileCache の説明、
  `examples/config.toml`。開発者向けの不変条件は `docs/dev/protocols-and-proxy.md`。

### ホットパス

- ワーカーの上の要求（キャッシュに当たる・`RESOLVE_CACHED` で開ける）に足したのは、スロットの版の読み取り 1 回（`Acquire`）と、
  キーの組み立て（スタックへ 8 + |rel| バイトの複製）だけ。ロック・確保・原子的な書き込みは足していない。以前の要求ごとの
  `full_path`（`PathBuf`）の確保、`sendfile_base_contains` の比較、HTTP/2・HTTP/3 のミスのたびのルートの探索と穴の一覧の前方一致は
  無くなった。
- offload へ回る要求は、`rel` の `Box<str>` とハンドルの `Arc` の複製（+1/−1）を持っていく（以前は `PathBuf` 2 つ）。
- 要求の `async fn` で `await` をまたぐ局所変数（読んで確かめた。`-Zprint-type-sizes` は使っていない）: 無くなったもの
  `full_path`（`PathBuf`）・`final_path`／`served_path`（`PathBuf`）・`containment`（`Option<RouteContainment>`）、足したもの
  `RootRef`（16 バイト）・`idx_rel`（`String`。索引を引くときだけ中身を持つ）・`sibling_rel`（`Option<Arc<str>>`。HTTP/1.1）。
- 計測: 下の「計測」（要求あたりのユーザー空間の命令数は静的配信の全部の行で 2〜22% 減り、確保はキャッシュに当たる要求で 1 つ減った）。

### リロードが監視を付け直す（N6。このチケットの 2 つ目のコミット）

- 事象: 監視（`watch = true`）は、設定の読み込みで付けた後は `cache::watch::register` が「付け済み」なら何もしなかった。監視が
  捉えない付け替え（`path` の上の段のディレクトリを名前の変更で差し替える。Linux 以外では上の段のリンクの付け替えも）の後の
  リロードは、新しいディレクトリのハンドルを置くが、監視は前のディレクトリ（名前を変えた先）に付いたままで、新しいディレクトリの
  中の変更を捉えず、`valid_duration_secs` まで前のファイルを返した。
- 修正: 監視は中身に付けたディレクトリの装置と inode を覚え（Linux はパスをたどった先、kqueue は中身の fd）、リロードのスロットの
  ハンドルが別のディレクトリを指していたら、監視をそのとき開いたディレクトリへ付け直して世代を進める（Linux は `reattach`、
  kqueue は `watch_root`。付けられなければ有効期限だけの動きに戻して次のリロードでやり直す）。ディレクトリのルートだけ（1 つの
  ファイルのルートは親を名前で見るので今までどおり）。開いていないスロット（読み込みで開けなかった）は付け直さない（開いた後の
  リロードで付け直す）。Windows は今のまま（中身の監視のスレッドへ開き直しを知らせる手段が無い。B-623）。データプレーンは
  変わらない（設定の読み込みのときだけ）。
- 文書: `compression-cache.md`（英日）の **Swapping `path`** に、監視が捉えない変更はリロードで反映され、リロードが監視を
  付け直すこと（Windows は除く）を書いた。F-339 の B-621 の行に (7) として足した。

## 確かめたこと

2026-12-09、aofish の WSL2〈Linux 6.6〉、debug ビルド。木は 5d7300af にこのチケット（B-584・B-583 の見直しを含む。N6 の前）を当てたもの。

- `cargo fmt --all -- --check`: 差分なし。
- `cargo clippy --all-targets -- -D warnings`（`full`・`--no-default-features`・`--no-default-features --features http2`・`full,epoll`・
  `full,mesh-istio,mesh-linkerd`）: 成功。
- `cargo test --lib --features full`: 1612 件通った。`cargo test --test integration_tests --features full`: 63 件通った。
- `cargo test --test standalone_e2e`（`full`・`full,epoll`）: どちらも 169 件通った。
- `cargo test --lib --no-default-features --features http2 -- cache:: static_response::`: 59 件通り、2 件
  （`static_response::tests::compression_wins_over_range`・`conditional_requests_use_the_representation_etag`）は B-607 の既知の失敗
  （`compression` の無いビルドで圧縮を期待する試験。この変更の前から落ちる）。
- 自己完結型 E2E `b621_`・`b604_`・`b595_`・`b582_` の繰り返し 20 回: `full`・`full,epoll` とも 20 回通った（1 回 9 件）。単体（T2・T4・T6・`check_rel`・`walk`）の繰り返し 20 回: 20 回通った（1 回 6 件）。
- 修正前の確かめは下の表（T1 は 61 秒の待ちで 1 回。コミットする試験の待ちは 2 秒）。

| 試験 | 修正前（取り下げた木 1c822568 に試験だけを足したビルド） | 修正後 |
|---|---|---|
| T1 自己完結型 E2E `b621_held_request_of_a_removed_route_opens_only_beneath_its_own_root`（`/pub/*`→`site/pub` と、IP 制限で断る `/*`→`site`。`pub/x -> ../private/secret.txt`。HTTP/1.1 の要求を本文の 1 バイト目で止め、`/pub/*` を外すリロードの後、本文を 20 秒ごとに 1 バイトずつ送って待ってから送り終える。コミットするのは 2 秒の待ち） | 失敗（61 秒〈猶予の 60 秒を超える〉で 1 回: `the held request of the removed route opened outside its root: 200 "top-secret"`。C1・C4） | 通る |
| C2 使い捨ての単体 `throwaway_b621_c2_outer_entry_inserted_after_the_reload_clear`（外側のルートの要求がリロードの前に開いたエントリを、内側のルートを足すリロードがキャッシュを捨てた後に入れる。コミットしない） | 失敗（`C2 inner route: hit=true contained=true`。内側のルートの要求が外側で開いたエントリに当たり、封じ込めの検査も通る） | 修正後の木には入れる順の問題が無い（キーがハンドルの id で分かれる）。単体 T2 `cache::static_file::tests::entries_opened_through_an_outer_handle_are_not_seen_by_an_inner_handle`（外側のハンドルで開いた open_file_cache・静的コンテンツキャッシュ・圧縮結果・事前圧縮の表の全部が、内側のハンドルから見えない）が通る |
| C5 使い捨ての単体 `throwaway_b621_c5_removed_root_opened_by_name`（設定から外したルートの要求が確かめた正規化したパスを、途中の段 `d` をルートの外へのリンクに差し替えた後に開く。コミットしない） | 失敗（`open_canonical` が外の `"secret"` を読んだ） | 修正後の木には名前で開く経路が無い。単体 T4 `cache::root::tests::a_held_handle_of_a_removed_route_never_opens_outside_after_a_swap`（スロットを落としてハンドルだけを持ち、`d` を相対・絶対の外へのリンクに差し替えても開かない）が通る |
| T3 自己完結型 E2E `b621_nested_root_index_and_sibling_never_leave_the_root`・`b621_nested_root_without_read_permission_never_borrows_the_outer_root`（入れ子の `/app/*`→`www/current/public`〈`precompressed = ["br"]`〉と `/*`→`www`。`docs/index.html` と `app.js.br` が内側のルートの外・外側のルートの中を指す。内側のルートが開ける・読み取りの権限が無い〈`0311`〉の 2 つ。キャッシュの有無の両方） | 通る（取り下げた木でも漏れなかった。C3 は読みで見つけたもので、この形では再現しなかった。新しいコードの守りとして残す） | 通る |
| 単体 T6 `cache::root::tests::switch_publishes_a_new_handle_and_old_requests_keep_the_old_one`（付け替えの後も前に取ったハンドルは前のディレクトリ、最新のハンドルは新しいディレクトリ。前のハンドルは退く） | — （修正前の木に無い API） | 通る |
| 単体 `cache::resolve::tests::check_rel_refuses_dot_dot_dot_empty_and_absolute_components`・`walk_follows_links_inside_the_root_and_refuses_links_outside` ほか `cache::resolve` の試験（どの OS でも `..`・`.`・空・絶対の段を断る。`openat2` の経路と 1 段ずつの経路で同じ結論） | — （修正前の木に無い API） | 通る |
| 自己完結型 E2E `b595_entry_opened_by_an_outer_route_is_not_served_to_an_unregistered_inner_route`（開けない内側のルートは 404 で、外側のハンドルを借りない。読み込みの警告は 1 回） | 失敗（B-595 の記録。基点 c010abca: `inner route: H1 returned 200 "top-secret", want 403`） | 通る |
| 自己完結型 E2E `b582_*` の 4 つ（リロードで足したルートの付け替え〈次のリロード・監視〉、外した入れ子のルート、seccomp と Landlock の下） | 失敗（B-582 の記録。基点 c010abca に試験だけを足したビルド） | 通る |
| 自己完結型 E2E `b604_search_only_directory_below_a_root_is_served`・単体 `search_only_directory_is_passed_through` | 失敗（B-604 の記録） | 通る |
| 自己完結型 E2E `b522_*`・`b546_*`・`b583_*`・`b584_*`（今までの付け替え・監視・圧縮結果の試験） | — | 通る |

### 計測

2026-12-10、aofish（16 論理 CPU の WSL2）。`tools/perf/proxy_ab.py` の F-357 の版（負荷の間のサーバのユーザー空間の命令数を要求の数で
割った `insn_per_req`）、リリースビルド（`full`・`full,epoll`）、交互に 5 ラウンド。基点 5d7300af と、このチケットの後に N6 を足した木
（N6 は設定の読み込みの経路だけを変える）。同じ基点のバイナリどうしの A/A を同じ条件で並べた。表は命令数の new/base（中央値。
括弧は A/A）。最小値どうしの比も中央値の比と 0.007 以内で同じ。

| 行 | io_uring・キャッシュあり | io_uring・キャッシュ無し | epoll・キャッシュあり | epoll・キャッシュ無し |
|---|---|---|---|---|
| `h1_file_3b` | 0.934 (0.9995) | 0.786 (1.0009) | 0.927 (1.0003) | 0.782 (0.9996) |
| `h1_file_54k` | 0.935 (0.9997) | 0.790 (0.9999) | 0.930 (1.0002) | 0.786 (0.9998) |
| `h2_file_3b` | 0.946 (0.9999) | 0.838 (1.0003) | 0.946 (1.0002) | 0.839 (1.0000) |
| `h2_file_54k` | 0.981 (0.9997) | 0.930 (0.9992) | 0.980 (1.0001) | 0.930 (1.0001) |
| `h3_file_3b` | 0.972 (1.0008) | 0.903 (1.0003) | 0.970 (0.9998) | 0.902 (1.0000) |
| `h1_proxy_3b`（転送。対照） | 0.998 (0.9992) | 0.998 (0.9998) | 0.999 (1.0007) | 0.998 (1.0001) |

- 静的配信の全部の行で命令数が減り、A/A のぶれ（±0.1%）を超えて増えた行は無い。例えば io_uring・キャッシュありの HTTP/1.1 の
  3B は 13,531 → 12,639、キャッシュ無し（`--no-file-caches`）は 16,174 → 12,704（要求ごとの `PathBuf` の確保と封じ込めの比較・
  ルートの表の探索が無くなった分）。
- 転送の対照は 4 つとも 0.998〜0.999（要求あたり約 30〜60 命令少ない。A/A の幅をわずかに外れるが減る向き）。転送の経路のコードは
  変えていない（静的配信の腕と同じ `async fn` にある局所変数が減った分のコード生成の差と見ているが、確かめていない）。
- サイクル・rps・CPU 時間（参考）は同じ機械の A/A でも 5〜10% 動く。静的配信の行のサイクルの比は 0.83〜1.02（A/A 0.96〜1.05）で、
  遅くなった傾向は無い。システム時間の比も A/A の幅（±15%）の中。
- 要求あたりの確保の数（`alloc-stats` のビルドの `veil_alloc_allocs_total` の差 ÷ 要求の数。h2load で 2 万要求、2 ワーカー）:
  HTTP/1.1 はキャッシュに当たる要求で 2.99 → 1.99、キャッシュ無しで 5.99 → 3.99（3B・54KB とも）。HTTP/2 はキャッシュありで
  3B 9.71 → 8.76・54KB 13.27 → 12.26、無しで 3B 15.75 → 11.62・54KB 19.24 → 15.26。増えた行は無い。
- HTTP/3 は QUIC 対応の h2load（この機械に既にあったもの）で測った。

### N6 の確かめ（2026-12-09、aofish の WSL2〈Linux 6.6〉、debug ビルド）

| 試験 | 修正前（このチケットの 1 つ目のコミットの木に試験だけを足したビルド） | 修正後 |
|---|---|---|
| 自己完結型 E2E `b621_reload_moves_the_watch_to_the_directory_it_opened`（`watch = true`・キャッシュあり。`site` を `site.old` へ名前を変えて新しい `site/www` を作り、リロードの後、新しいディレクトリの中のファイルを名前の変更で同じ更新時刻のまま置き換える。監視の開き直しの info は 1 回） | 失敗（`after replacing a file inside the new directory: not every protocol returned 200 "release-3" within 20s: [(H1, 200, "release-2"), (H2c, 200, "release-2"), (H2Tls, 200, "release-2"), (H3, 200, "release-2")]`） | 通る |

- `cargo fmt --all -- --check`: 差分なし。`cargo clippy --all-targets -- -D warnings`（`full`・`full,epoll`・`--no-default-features`・
  `full,mesh-istio,mesh-linkerd`）: 成功。
- `cargo test --lib --features full -- cache::`: 145 件通った。`cargo test --test standalone_e2e -- b621_ b546 b583 b584 b522 b582`
  （`full`・`full,epoll`）: どちらも 21 件通った。
- `b621_reload_moves_the_watch`・`b583`・`b546_watch` の繰り返し 20 回: `full`・`full,epoll` とも 20 回通った（1 回 7 件）。

## 残り

- 並行するリロード（SIGHUP・管理 API・VDS）は直列にしていない（以前から。ルートのハンドルは設定の中にあるので、このチケットの
  範囲では混ざらない）→ B-622。
- Windows は確かめてから名前で開く・リロードで監視を付け直さない → B-623。
- 消して作り直したファイルが前の inode の番号を受け継ぎ、大きさと更新時刻も同じなら同じファイルと見なす（`FileIdent`）→ B-624。
- feature を絞ったビルドでだけコンパイルする試験を、どの CI のジョブもコンパイルしていない → B-625。
- FreeBSD・OpenBSD・NetBSD・macOS・Windows では実行して確かめていない（コードを読んでコンパイルが通る形にしただけ）。変えた関数:
  `cache::watch` の kqueue の `handle`（最後の段の差し替えで `follow_slots`）・`watch_root`・`content_dir`・`platform_reattach`（N6）、
  Windows の `run`／`follow_path`、`security::capsicum` の `open_dir_below_startup_root`・`with_resolved_root`（読み込みのときだけ）・`resolve_in` 等の削除、
  `entry.rs` の FreeBSD の起動時の表の登録、`cache::resolve` の各 OS の `RootDir`。

## 関連

- B-582・B-594・B-595・B-604（このチケットで直した）・B-305・B-321・B-349・B-431・B-432・B-522・B-546・B-547・B-583・B-584・F-153・F-178・F-304
