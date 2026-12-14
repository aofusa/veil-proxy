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
    id を持つ不変の値。1 つのファイルのルートは、`path` の親ディレクトリ（途中のリンクはたどる）を開き、設定に書いた名前を
    そのまま持つ（2 回目で変えた。最初は正規化したファイルの親と、リンクの先の名前を持った）。落とすと fd を閉じ、id を捨てた id の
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
  `RouteMatch::Owned`（トラフィック制御が要求ごとに作る `Backend`）は、表に写していないので、ワーカーごとの写し（スレッドローカルの
  `Rc`。版が変わったら写し直す）から借りる（2 回目で変えた。最初はスロットから `load_full` で読み、要求ごとに全ワーカー共有の参照
  カウントを増減した）。要求の経路にロックは無い。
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
- `Content-Type` は要求の名前から決める（以前はリンクの先の名前から）。1 つのファイルのルートは `path` に書いた名前から（2 回目）。

### キャッシュ

- open_file_cache・静的コンテンツキャッシュ・圧縮結果のキャッシュ・事前圧縮の兄弟の表のキーは、ハンドルの id（8 バイト）と `rel`
  （`At::with_key` がスタックの 8 + 1024 バイトの領域に組む。2 回目で、ワーカーの上で開ける長さ〈1024 バイト未満〉まで確保しない
  大きさにし、領域を 0 で埋めないようにした。長いものだけヒープ）。別のハンドルを通る要求にはエントリを見せない。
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
  リロードで付け直す）。2 回目で、付け直すのは設定を入れ替えた後（`after_reload`）に移し、kqueue はスロットのハンドルの fd の
  複製から付け、付けてから前の監視を外すようにした。1 つのファイルのルートも、ファイルのあるディレクトリのルートとして付け直す
  （下の「2 回目」）。Windows は今のまま（中身の監視のスレッドへ開き直しを知らせる手段が無い。B-623）。データプレーンは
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

## 2 回目（2026-12-13。独立したレビューと、ほかの OS での最初のビルドの指摘）

### 1 つのファイルのルート（破壊的な変更）

- 事象（レビュー）: 1 つのファイルのルートは、読み込み・監視の開き直し・遅れて開く・登録簿で `path` を正規化し、リンクの先の
  親ディレクトリと先の名前を持った。`path` の最後の段がリンクなら、ディレクトリに書ける者がリンクを外（`/etc/...` など）へ
  向けると、次の開き直しからその先を配った（v0.11.0 も読み込みのときに解決した先を配った）。`Content-Type` も先の名前から決まった。
- 修正: 1 つのファイルのルートは、**ファイルのあるディレクトリのルートを、その 1 つの名前に限ったもの**にした。
  - ハンドルは `path` の親ディレクトリ（字句の親。途中のリンクはたどる）を開き、名前は設定に書いた名前のまま持つ
    （`root::file_root_parts`・`open_target`）。名前はどこでも解決しない（`open_target`・`follow`・`open_lazily`・登録簿）。
  - 要求はハンドルの下で名前を開く（`openat2(RESOLVE_BENEATH)` 等。ディレクトリのルートと同じ入口）。ディレクトリの中にとどまる
    リンクは要求のたびにたどり（付け替えはリロード無しで次の要求から見える）、外へ出るリンクは開かない（404）。
  - 読み込みの検査（`config::loaded::check_file_route_stays_in_its_directory`。`veil -t`・起動・リロード）: 名前が外へ出るリンク
    なら設定の誤り（`File route path '...' resolves to '...', outside the directory that holds it ('...'): ...`）。確かめるだけで、
    解決した先は使わない。無い `path` は今までどおり設定の誤り（`validate`）。あるのに読めないファイルは warn を 1 回出して続ける
    （要求は 404）。FreeBSD の capability mode の中のリロードは絶対パスを解決できないので確かめない（要求の open が断る。3 回目で、要求と同じ fd の
    経路で確かめるようにした）。
  - 監視と追従は、ファイルのあるディレクトリのルートと同じ: Linux は途中のリンク（`sync_links`）とそのディレクトリの最後の段
    （親の `Owner::Parent`）、中身はそのディレクトリだけ（`Owner::FileDir`。配下は見ない）。kqueue は、ハンドルの fd の複製から
    そのディレクトリを付け、その 1 つの名前だけを見る（`Kind::Dir { only }`）。Windows はそのディレクトリ（配下なし）とその親。
    ファイルそのものの差し替え・付け替えは世代を増やすだけ（どの OS でも）。
  - `Content-Type` と事前圧縮の兄弟は設定に書いた名前から（`At::mime` は使っていなかったので消した）。
  - FreeBSD の capability mode: 起動時の静的配信のディレクトリの表（`STATIC_DIRS`）に、`sendfile` の 1 つのファイルのルートは
    ファイルのあるディレクトリを入れる（以前は飛ばしたので、ディレクトリのルートの下に無い 1 つのファイルのルートを含むリロードを
    断った）。開き方はディレクトリのルートと同じ（`open_dir_below_startup_root`）。
  - サンドボックスの許可（OpenBSD の unveil・macOS の Seatbelt）: `sendfile` の 1 つのファイルのルートはファイルのあるディレクトリを
    読めるようにする（ルートはそのディレクトリを開き、遅れて開く・監視の開き直し・中のリンクはサンドボックスの後に起きる）。
    `mode = "memory"` とディレクトリのルートは `path` のまま。**振る舞いの変更**（サンドボックスがプロセスに読ませる範囲が広がる）:
    v0.11.0 の unveil・Seatbelt はそのファイルだけを許し、FreeBSD の capability mode はそのルートのディレクトリの fd を開かなかった
    （ディレクトリとして開けないルートは飛ばした）。今は OS のサンドボックスの下で、1 つのファイルのルートはファイルを置いた
    ディレクトリ全体を読み取りだけで読ませる（そのディレクトリのディレクトリのルートと同じ。macOS の Seatbelt が設定のファイルに
    ディレクトリごと許すのと同じ方針）。veil に読ませてはいけないファイルはそのディレクトリに置かない、と利用者の文書に書いた。
  - 登録簿: 1 つのファイルのルートは読み込みのたびに新しいスロット（今までどおり。名前のリンクを付け替えてリロードしたら、前の
    ハンドルの id で入れたエントリを使わせない）。
- 文書: `routing.md`（英日）の「Static File (Exact Match)」と「Symbolic Links in `path`」（「リロードまで 404」と「監視が追う」の
  食い違いを直し、破壊的な変更として書いた）、`compression-cache.md`（英日）の監視の仕組み、`security.md`（英日）の
  「6. OpenBSD `unveil`, FreeBSD Capsicum and static file routes」と Seatbelt の節、`examples/config.toml`（`enable_unveil`・
  `capsicum_capability_mode`・`open_file_cache_watch`・File のルートの例）、F-339 の (2)(3)(4)(8)。

### 見直しの追加（2026-12-13。S1〜S3）

- S1（サンドボックスの範囲）: 上の「振る舞いの変更」を `security.md`（英日）に新しい節（6）として書き（unveil・capability mode の
  下で静的ルートが読ませる範囲。ディレクトリのルート・1 つのファイルのルート〈ファイルを置いたディレクトリ〉・`mode = "memory"`
  〈ファイルだけ〉。「Changed in 0.12.0」）、Seatbelt の節から指した。`examples/config.toml` の `enable_unveil` にも書いた。
  BSD の security-e2e（`tools/qemu/bsd-security-e2e-guest.sh`）に 1 つのファイルのルートの確かめを足した（OpenBSD は
  `enable_unveil = true`、FreeBSD は capability mode。キャッシュと `watch = true`）: (i) 配る、(ii) SIGHUP の後も配る（同じ
  ディレクトリの 1 つのファイルのルート `/alt.txt` を足したリロードが通ったことを `/alt.txt` で見る。断られたリロードは前の設定の
  ままなので `/robots.txt` だけでは区別できない）、(iii) 名前を同じディレクトリの別のファイルへ付け替えるとそちらを配る、(iv)
  ディレクトリの外（別のルートの下でサンドボックスからは読める `www/sf-out.txt`）へ付け替えると 404 で、中へ戻すと戻る。
  これだけを回すには `SEC_E2E_ONLY=single-file tools/qemu/bsd-vm.sh <openbsd|freebsd> x86_64 security-e2e`（ゲストでは
  `sh bsd-security-e2e-guest.sh <os> <veil> single-file`）。全部を回すときも OpenBSD・FreeBSD で走る。
- S2（Kubernetes の ConfigMap・Secret のボリューム）: `dir/..ts1/robots.txt`、`dir/..data -> ..ts1`、
  `dir/robots.txt -> ..data/robots.txt` の形の試験を足した。単体 `cache::resolve::tests::kubernetes_configmap_volume_layout_opens_through_dot_dot_data`
  （`..` で始まる名前を `check_rel` が断らないことを固定し、openat2 の経路と 1 段ずつの経路〈`open_by_hint`〉の両方で v1 → kubelet
  と同じ更新〈`..ts2` に書き、`..data_tmp -> ..ts2` を `..data` の上へ差し替え、`..ts1` を消す〉→ v2）と、自己完結型 E2E
  `b621_kubernetes_configmap_volume_update_is_followed_by_the_watch`・`b621_kubernetes_configmap_volume_update_is_served_once_the_cache_expires`
  （どの unix でも。1 つのファイルのルート `/robots.txt` とディレクトリのルート `/cm/*` の両方。設定が読み込めて v1、更新の後は
  `watch = true` なら有効期限 3600 秒のまま v2、監視なしは有効期限 2 秒の後に v2。全プロトコル）。
- S3（kqueue と、名前がリンクの 1 つのファイルのルート）: kqueue の中身の監視は設定に書いた名前（`only`）だけで、走査はリンクを
  たどらないので、リンクの先のファイルのその場の書き換えは見えない（先の差し替え・リンクの付け替えはディレクトリの vnode で見える。
  inotify・ReadDirectoryChangesW はそのディレクトリの中の変更をどれも見る）。たどる処理は足さず、`compression-cache.md`（英日）の
  1 つのファイルのルートの監視の項に書いた: kqueue の OS では先のファイルのその場の書き換えは `valid_duration_secs` の後、先の
  差し替えとリンクの付け替えはすぐ。監視はそのディレクトリの配下を見ないので、先が別のディレクトリ（ConfigMap の `..data/`）の中だけの
  変更はどの OS も `valid_duration_secs` の後（kubelet の `..data` の付け替えは監視するディレクトリの中なのですぐ）。ディレクトリの
  ルートには同じ文は無い（配下の通常ファイルは全部見るので、中を指すリンクの先も見える）。

### そのほかの修正

- macOS の単体試験（nightly）: `walk_follows_links_inside_the_root_and_refuses_links_outside` が `resolve.rs:869` で `Os { code: 20,
  kind: NotADirectory }`。原因: 1 段ずつ開く経路の途中の段（`O_DIRECTORY | O_NOFOLLOW`）がリンクに当たると、macOS は
  `O_DIRECTORY` を先に確かめて `ENOTDIR` を返す（Linux の `O_PATH` の段と同じ errno。ほかの OS は `ELOOP` 等）。手掛かりの経路で
  確かめ直す条件（`step_hit_link`）が Linux だけだったので、ルートの中を指す途中のリンク（`current/css/a.css`・`current/`）が 404
  になった。修正: どの OS でも `ENOTDIR` で手掛かりの経路へ回す（ファイルの下を求めたときは手掛かりの経路も開けずに断る）。
- Windows の単体試験（nightly）: `check_rel_refuses_dot_dot_dot_empty_and_absolute_components` が `resolve.rs:813` で
  `a file is not a directory`。原因: Windows の経路は正規化したパスを名前で開き、正規化が末尾の区切りを落とすので、`in.txt/` が
  ファイルを開いた。修正: 名前が `/` で終わるのにディレクトリでなければ断る。unix の手掛かりの経路にも同じ確かめを足した（正規化が
  `/` を落とす OS で、`ENOTDIR` から手掛かりの経路へ回ったファイルを開かない）。
- CI の `cargo doc`（`-D warnings`）: 1 回目の木は公開のモジュールの文書から非公開の項目（`RootDir`・`RootDir::open_cached`・
  `RootBinding::pin`）へのリンクが 4 つあり、`rustdoc::private_intra_doc_links` で落ちた（`resolve.rs` の 4・18・24 行、`root.rs` の
  12 行）。リンクにせず名前だけを書いた。
- キャッシュの 4 つ全部（open_file_cache・静的コンテンツ・圧縮結果・事前圧縮の兄弟）: 入れた後にハンドルが退いていないかを確かめ
  直し、退いていたら入れたものを除く（入れる前の確かめから入れるまでの間に、付け替え・リロードが退かせて掃除を済ませていると、
  そのエントリは次にその id を掃く者がいない）。ミスの経路だけ。
- kqueue の中身の監視は、スロットのハンドルの fd の複製（`StaticRoot::dup_dir_fd`）から付ける。付け直し（監視の追従・リロード）は
  新しい監視を付けてから前の監視を外し（付けられなければ前のまま）、capability mode に入った後は絶対パスを開かない（親の監視は
  capability mode の外だけ付け直す）。FreeBSD の静的配信のディレクトリの fd の権利に `CAP_EVENT` を足した（`EVFILT_VNODE` の
  登録に要る。配下を `openat` で開いた fd も権利を受け継ぐ。`fstatat` に要る `CAP_FSTATAT` は `CAP_FSTAT | CAP_LOOKUP` で既に
  ある。新しい syscall は無い）。監視の通知の処理は、配っているディレクトリ（ハンドル）と監視の付いているディレクトリを比べる。
- 変わっていない確かめ（監視の通知のたびの `follow`）は、開いたもの（`Target`）をハンドルと比べるだけで、id を取らない・掃除の列へ
  積まない。掃除は id を並べて重複を除き、キーの id を二分探索で照合する（`sweep_ids`）。
- `register`（設定の読み込み）は、付いている監視と別のディレクトリのハンドルを見たら記録するだけにし、付け直しは設定を入れ替えた
  後（`watch::after_reload`）に行う（後の段で失敗した読み込みが、動いている設定の配るディレクトリから監視を外さない）。NetBSD の
  chroot の後の組み立て直しも、その後で `after_reload` を呼ぶ。
- ワーカーの上の `open_cached`: `O_NONBLOCK` を外すのは `F_SETFL(0)` 1 回（1 回目は `F_GETFL` と `F_SETFL` の 2 回にしていた。
  cb521c96 と同じに戻した）。読んでから書くのは offload の経路だけ。スタックに置けない長い名前（1024 バイト以上）はワーカーの上で
  確保せず offload へ回す。名前とキーのスタックの領域は 0 で埋めない（`MaybeUninit`。写した分だけを読む）。
- 表の外の束縛（トラフィック制御が要求ごとに作る `Backend`）: 要求ごとの `load_full`（全ワーカー共有の参照カウントの増減）を
  やめ、ワーカーごとの写し（スレッドローカルの `Rc<Arc<StaticRoot>>`。版が変わったら写し直し、アイドル点で古いものを手放す）から
  借りる。レビューの案（`arc_swap` の `load()` の Guard で借り、offload のときだけ `Arc` を持つ）は、要求の処理がハンドルを
  `.await` をまたいで持つので、clippy の `await-holding-invalid-types`（B-501。Guard を `.await` をまたいで持たない）に当たる。
  ワーカーの間の共有の書き込みが無い形として写しにした。`Backend` そのものの要求ごとの複製は B-654 に分けた。

### 要求あたりのシステムコール（Linux。コードを読んで数えた）

静的配信の 1 要求が、ファイルを開いて属性を得るまでに出すシステムコール（応答を送る分〈io_uring の提出・`sendfile`・`splice`〉と
offload の受け渡しは除く）。`d` は `path` の段の数。

| 経路 | v0.11.0 | cb521c96（基点。main の B-621 の前） | 1 回目（7b39bc56） | 2 回目 |
|---|---|---|---|---|
| キャッシュに当たる（open_file_cache と静的コンテンツキャッシュ） | 0 | 0 | 0 | 0 |
| ミス・ワーカーの上で開く（`RESOLVE_CACHED`）: ディレクトリのルート | 無い（F-304 の前。ミスは全部 offload） | 3（`openat2`・`statx`・`fcntl(F_SETFL)`） | 4（`openat2`・`statx`・`fcntl(F_GETFL)`・`fcntl(F_SETFL)`） | 3（`openat2`・`statx`・`fcntl(F_SETFL)`） |
| ミス・ワーカーの上で開く: 1 つのファイルのルート | 無い | 使わない（ほかのディレクトリのルートの下に無ければ表に無いので offload） | 4（同上。開くのはリンクの先の名前） | 3（同上。開くのは設定に書いた名前） |
| ミス・offload で開く: ディレクトリのルート（表にある / ハンドル） | 2（`openat2`・`statx`） | 2（`openat2`・`statx`） | 4（`openat2`・`statx`・`F_GETFL`・`F_SETFL`） | 4（同上） |
| ミス・offload で開く: 1 つのファイルのルート | d + 2（ほかのルートの下に無ければ `realpath` の段ごとの `readlink` 約 d・パスの `statx`・`openat`） | d + 4（`realpath` の段ごとの `readlink` 約 d・`openat`・`F_GETFL`・`F_SETFL`・`statx`） | 4 | 4 |

- 1 回目・2 回目の offload の経路の 2 回の `fcntl` は、`O_NONBLOCK` で開くようになった分（名前付きパイプの open で offload の
  スレッドを止めない。cb521c96 の表のルートの offload は `O_NONBLOCK` を付けずに開いた）。
- 計測で確かめた（2026-12-13、aofish、リリースビルド。libc の関数と `syscall(2)` を差し替える共有ライブラリを `LD_PRELOAD` して
  ワーカーと offload のスレッドの呼び出しを数え、要求の数で割った。HTTP/1.1 は wrk、HTTP/2 は h2load で 2 万要求、`3B` のファイル。
  全部 2xx）。数えるのは libc の関数の単位（`realpath` の中の `readlink` 等は数えない）。ファイルはページキャッシュにあるので、
  ミスは全部ワーカーの上で開けた（offload の経路は通らない）:

  | 木 | キャッシュ | ディレクトリのルート（h1・h2） | 1 つのファイルのルート h1 | 1 つのファイルのルート h2 |
  |---|---|---|---|---|
  | cb521c96（io_uring・epoll） | あり | 0 | 0 | 0 |
  | cb521c96（io_uring・epoll） | 無し | 3（`openat2`・`statx`・`F_SETFL`） | 5（`realpath`・`open`・`F_GETFL`・`F_SETFL`・`statx`。offload） | 6（同じ ＋ `statx` 1） |
  | 2 回目（io_uring・epoll） | あり | 0 | 0 | 0 |
  | 2 回目（io_uring・epoll） | 無し | 3（`openat2`・`statx`・`F_SETFL`） | 3（`openat2`・`statx`・`F_SETFL`。ワーカーの上） | 3（同じ） |
- 表の外の束縛の要求（トラフィック制御）は、システムコールは変わらず、共有の原子的な増減 2 回（`load_full` の `Arc` の +1/−1）が
  スレッドローカルの `Rc` の +1/−1 になった。

### ほかの unix でも回す自己完結型 E2E

`tests/standalone/static_root_reload_tests.rs` の試験は、1 つのファイルのルートの 2 つと B-522・B-584 のほかは Linux だけに
していた（FreeBSD の 1 回目の木では 5 つだけがコンパイルされた）。封じ込めとリロードの試験は 1 段ずつ開く OS でこそ成り立たないと
いけないので、Linux にしか無いものに依らない試験はどの unix でも回す（規則は `docs/dev/workflow-and-testing.md`）。

- どの unix でも: `b546_without_watch_symlink_switch_waits_for_reload`（監視なし）、`b582_route_added_by_reload_follows_a_switch_on_the_next_reload`、
  `b582_watch_follows_a_switch_of_a_route_added_by_reload`（最後の段の付け替え。kqueue も追う）、
  `b582_outer_root_sees_current_files_after_a_nested_root_is_removed`、`b595_entry_opened_by_an_outer_route_is_not_served_to_an_unregistered_inner_route`
  （外側のルートが探索の権限だけの `pub` を通って返すことの確かめだけ Linux。`openat2`・`O_PATH` に依る。内側のルートが外側を
  借りないことはどの unix でも確かめる）、`b621_held_request_of_a_removed_route_opens_only_beneath_its_own_root`、
  `b621_nested_root_index_and_sibling_never_leave_the_root`、`b621_nested_root_without_read_permission_never_borrows_the_outer_root`、
  `b621_reload_moves_the_watch_to_the_directory_it_opened`（N6。kqueue は付け直しを `kq::reattach` で）、
  `b621_a_refused_reload_keeps_the_watch_on_the_directory_being_served`、1 つのファイルのルートの 2 つ（前から）。
- Linux だけ（理由）: `b546_watch_follows_symlink_switch_without_reload`（2 つ。まだ無い先が現れるのを待つ監視は inotify の待ちの
  watch。kqueue は先のディレクトリの作成を見ない）、`b583_*`（2 つ。途中の段のリンクの監視は inotify だけ）、`b522_…_under_seccomp_and_landlock`・
  `b546_watch_under_seccomp_and_landlock`・`b546_watch_added_by_reload_runs_inside_landlock`・`b582_routes_added_and_removed_by_reload_under_seccomp_and_landlock`
  （seccomp・Landlock）、`b604_search_only_directory_below_a_root_is_served`（探索の権限だけのディレクトリを通るのは途中の段の
  `O_PATH` と `openat2`。ほかの OS の途中の段は読み取りで開く）。
- 監視の単体試験 `cache::watch::tests::watcher_follows_a_single_file_root_through_its_directory`（inotify・kqueue・
  ReadDirectoryChangesW）: 1 つのファイルのルートの `mv` の差し替え・上書き・ディレクトリそのものの差し替えとその後の変更・
  （unix）名前を中のリンクに替える。

### 2 回目の直したことの試験が 7b39bc56 で落ちること（aofish の WSL2、full と full,epoll）

| 試験 | 7b39bc56 での失敗 |
|---|---|
| `cache::root::tests::file_root_is_the_directory_and_the_configured_name` | `left: Some("robots-v2.txt") right: Some("robots.txt")`（リンクの先の名前を持った） |
| `cache::root::tests::an_unchanged_probe_takes_no_id` | `1000 unchanged probes drew 1003 handle ids` |
| `cache::compressed::…::a_result_made_while_the_root_was_retired_is_not_kept` | `a result made while the root handle was retired stayed in the cache`（`left: 1 right: 2`） |
| `b621_single_file_route_whose_link_leaves_its_directory_is_a_config_error` | `veil -t accepted a single-file route whose link leaves its directory (… exit status 0)` |
| `b621_single_file_route_follows_a_link_inside_its_directory_only` | `at startup: H1 returned 200 "robots-v1" (application/octet-stream), want … (text/plain from the configured name)` |
| `b621_a_refused_reload_keeps_the_watch_on_the_directory_being_served` | `after replacing a file in the directory the running configuration serves: not every protocol returned 200 "release-3" within 20s`（全プロトコルが `release-1`） |

macOS・Windows の 2 つは nightly（7b39bc56）の失敗そのもの（上の「そのほかの修正」）。kqueue の監視（決め事 3）は Linux では
落とせない（他の OS の nightly・ゲストで確かめる）。`open_cached` の syscall（6）と表の外の束縛（7）は性能の変更で、振る舞いの
試験は無い。

### 2 回目の確かめ（2026-12-13）

aofish の WSL2（Linux 6.6）で回したのは次だけ（全部の行列は、コーディネータがこの木のスナップショットから GitHub の ci.yml・
nightly・bindings.yml で回す）。木は 7b39bc56 に 2 回目（見直しの S1〜S3 を含む）を当てたもの。

- `cargo fmt --all`: 差分なし（`-- --check` も成功）。
- `cargo clippy --all-targets -- -D warnings`: `full`・`full,epoll` とも成功。S1〜S3（文書・試験・台本だけ）の前の同じ非試験の
  コードでは、`--no-default-features`・`--no-default-features --features http2`・`full,mesh-istio,mesh-linkerd` も成功していた。
- `cargo test --lib --features full -- cache:: static_response:: config::`: 369 件通った（`kubernetes_configmap_volume_layout_opens_through_dot_dot_data` を含む）。
- `cargo test --test standalone_e2e -- static_root_reload_tests::`（`full`・`full,epoll`）: どちらも 28 件通った（どの unix でも
  回すようにした試験と `b621_kubernetes_*` の 2 つを含む）。
- 繰り返し 20 回（`full`・`full,epoll` のそれぞれ）: 自己完結型 E2E `b621_`・`b595_`（1 回 10 件）20 回通った。単体
  `cache::root::`・`cache::watch::`・`cache::resolve::`・`a_result_made_while_the_root_was_retired`（1 回 29 件）20 回通った。
- GitHub に任せたもの: `--no-default-features`・mesh の clippy、`cargo doc`（`-D warnings`）、単体の全部、統合、proptest、
  Windows・macOS の nightly、bindings。自己完結型 E2E の全部は今の GitHub のどのワークフローも回さない（nightly は `privileged_` の
  試験だけ）ので、aofish ではこのチケットの試験のファイル（上）だけを回し、全部はコーディネータが足す nightly のジョブ（F-365）と
  BSD のゲストに任せた。BSD のゲスト（ビルド・試験・security-e2e の 1 つのファイルのルートの確かめ）はコーディネータが回す。
- S2 の試験は守りの試験（直した振る舞いの試験ではない）なので、修正前の確かめは取っていない。

### 2 回目の計測（2026-12-13、aofish の WSL2、リリースビルド）

`tools/perf/proxy_ab.py`（`insn_per_req`）、交互に 5 ラウンド。基点 cb521c96 と 2 回目の木（S1〜S3 を含む。S1〜S3 は非試験の
コードを変えない）。A/A は基点どうし（同じ版を別に作ったバイナリ）。表は命令数の new/base の中央値（括弧は A/A）。

| 行 | io_uring・キャッシュあり | io_uring・キャッシュ無し | epoll・キャッシュあり | epoll・キャッシュ無し |
|---|---|---|---|---|
| `h1_file_3b` | 0.934 (1.000) | 0.780 (1.000) | 0.923 (0.999) | 0.775 (1.000) |
| `h1_file_54k` | 0.937 (1.001) | 0.785 (1.000) | 0.929 (0.999) | 0.780 (1.000) |
| `h2_file_3b` | 0.947 (1.000) | 0.836 (1.000) | 0.941 (1.000) | 0.833 (1.000) |
| `h2_file_54k` | 0.982 (1.000) | 0.930 (0.999) | 0.979 (0.999) | 0.928 (1.001) |
| `h3_file_3b` | 0.970 (1.000) | 0.900 (1.000) | 0.968 (1.000) | 0.898 (1.000) |
| `h3_file_54k` | 0.997 (0.999) | 0.987 (1.000) | 0.996 (1.000) | 0.987 (1.000) |
| `h1_proxy_3b`（転送。対照） | 0.996 (1.000) | 0.997 (1.001) | 0.996 (1.002) | 0.997 (1.001) |

- 1 回目（基点 5d7300af）の比と同じか少し良い（例: io_uring・キャッシュ無しの `h1_file_3b` 0.786 → 0.780、epoll・キャッシュありの
  `h1_file_3b` 0.927 → 0.923）。静的配信の行で A/A の幅を超えて増えた行は無い。io_uring・キャッシュありの HTTP/1.1 の 3B は
  13,514 → 12,620、キャッシュ無しは 16,164 → 12,612 命令。
- 転送の対照は 4 つとも 0.996〜0.997（要求あたり 65〜106 命令少ない。A/A の幅をわずかに外れるが減る向き。1 回目と同じ見立て）。
- サイクル・rps（参考）は A/A でも ±10% 動く。静的配信の行のサイクルの比は 0.84〜1.03 で、遅くなった傾向は無い。

## 3 回目（2026-12-13。2 回目の木の見直しの指摘）

### R3-A: ルートの下のリンクをパスでなく fd から解決する（見直しの single-file-containment-1・3）

- 事象: 2 回目までの、`openat2` の `EXDEV` の後と 1 段ずつ開く経路がリンクに当たった後の経路（`open_by_hint`）は、ルートを
  開いたときに正規化したパスへ要求の名前をつないで `canonicalize` し（パスでリンクを解決し）、結果がルートの正規化したパスの
  下なら、その下の部分をルートの fd の下で開き直した。
  - ルートのディレクトリを名前ごと差し替えると（`www` を `www.x` へ移して別の `www` を作る）、新しい `www` のリンクを読んで、
    古いディレクトリ（開いている fd）の下の別のファイル（`secret.key`）を配った（single-file-containment-3）。
  - FreeBSD の capability mode の中では絶対パスを解決できないので使わず（`!is_capability_mode()` で外した）、ルートの中を指す
    絶対リンクの名前は 404 で、そういう名前の 1 つのファイルのルートを含むリロードは変わっていなくても断られた
    （single-file-containment-1）。
  - 読み込みの検査（`check_file_route_stays_in_its_directory`）は別の実装（パスの `canonicalize`）で、要求と結論が食い違い得た。
- 修正: `cache::resolve`（unix）の `resolve_beneath(root_fd, canonical, rel)`（fd からリンクを解決する経路）。ディレクトリの
  fd に対する `*at()` だけを使う。
  - 名前を 1 つずつ `O_NOFOLLOW` で開く（途中の段は `STEP_FLAGS`、最後の段は今までと同じ `LAST_FLAGS`、要求の最後の `/` は
    `O_DIRECTORY`）。開いた途中の段の fd を積む。
  - 開けなかった errno がリンクの断りかもしれない（`ELOOP`・`ENOTDIR`、FreeBSD の `EMLINK`、NetBSD の `EFTYPE`）なら、
    `fstatat(AT_SYMLINK_NOFOLLOW)` でリンクか確かめ、リンクならそのリンクのあるディレクトリの fd から `readlinkat` で先を読む。
  - 相対の先は残りの前へつなぐ。`..` は積んだ fd を 1 つ戻し、ルートより上へは出さない（`LeavesRoot`）。
  - 絶対の先は、ルートを開いたときに正規化したパスを名前の単位の前置きとして字句のまま外し（前置きは名前で引かない）、
    残りをルートの fd からやり直す。前置きでなければ断る（`LeavesRoot`）。先の最後の `/` はディレクトリを求める。
  - 展開は 40 回まで（超えたら `ELOOP`）、積む深さは 128 まで（超えたら `ENAMETOOLONG`）。
  - 呼ぶ所: Linux は `openat2` が `EXDEV`・`ELOOP` で断った後（offload の中）。FreeBSD は `O_RESOLVE_BENEATH` が `ENOTCAPABLE`
    で断った後（capability mode の中でも外でも。除外を消した）。OpenBSD・NetBSD・macOS（と `openat2` の無い Linux）は 1 段ずつ
    開く経路がリンクに当たった後。capsicum の `open_static_ro`・`stat_static`（設定の読み込み・capability mode の中の
    リロード）も `ENOTCAPABLE` の後に同じ関数を使う（`retry_outside_capmode` を消した。4 回目の R4-1 で、capability mode の
    外では戻した）。
  - 読み込みの検査は、ディレクトリを `RootDir::open` で開いて名前を `open_file` で開く（要求と同じ関数）。外へ出る
    （`LeavesRoot`）なら設定の誤り（メッセージに、中にとどまるリンクの形と、絶対リンクが始まるべきパスを書いた）、無いなら
    `validate` に任せ、ほかの誤りは警告。capability mode の中でも確かめる。
  - 消したもの: `open_by_hint`・`walk_or_hint`・`step_hit_link`・`is_symlink_refusal`・`retry_outside_capmode`。
- **振る舞いの変更**（ディレクトリのルートの中のリンクも）: (a) ルートより上へ出て戻る相対のリンク（`/var/www` の中の
  `../www/x`）は断る（2 回目までと v0.11.0 は `canonicalize` の結果が中なので配った）。(b) 絶対のリンクはルートの正規化した
  パスで始まるものだけたどる（別名のパスで書いたもの〈macOS の `/var/...` と `/private/var/...`、設定の `path` の途中のリンクを
  通るパス〉は断る）。(c) capability mode の中でも、中を指す絶対リンクを配り、リロードで確かめる。`routing.md`（英日）の
  「Symbolic Links in `path`」に新しい項を足し、capability mode の項を直した。F-339 の (3)(8) を直して (9) を足した。
- 要求の経路に残るパスで解決する呼び出し（`canonicalize`・`realpath`・絶対パスの `open` を grep した）:
  - `RootDir::open`（`canonicalize` とルートの絶対パスの `open`）: 設定の読み込み・監視のスレッドのほかは、読み込みのときに
    開けなかったルートを最初の要求が開くとき（`RootSlot::open_lazily`。offload の中、そのルートを開けるまで）だけ。ルートの
    下の名前には使わない。
  - Windows の `open_file`（`canonicalize` してルートの下か比べてから名前で開く。B-623 のまま）。
  - ほかの `canonicalize` は設定の読み込み・起動・試験だけ（`config::loaded`・`config::validate`・`config::sandbox_paths`・
    `cache::root::file_root_dir_is_filesystem_root`・`security` の起動時の表と Seatbelt のプロファイル）。要求の経路の
    `std::fs::read`（`proxy::buffered`・`proxy::cache_lookup`）はディスクキャッシュ（veil が書いたファイル）で、静的配信の
    ルートではない。
- 試験: 単体 `cache::resolve::tests::link_shapes_resolve_beneath_the_root_only`（下の表の 24 行を、`open_file`・1 段ずつ・
  fd の経路の 3 つで）、`replaced_directory_never_serves_another_file_of_the_old_directory`、
  `component_swapped_for_a_link_mid_walk_never_leaves_the_root`（解決の途中で、開いた段の下の名前を外への絶対リンク・外への
  相対リンクに替える。中の別の名前に替えたものはたどる）、`link_expansions_are_bounded`（40 本は通り 41 本は `ELOOP`）。
  読み込みの検査と要求の一致: `config::loaded::r3a_single_file_agreement_tests`（13 行。同じフィクスチャで、検査の結論と
  3 つの経路の結論を比べる）。BSD の security-e2e の single-file に「(v) 中を指す絶対リンク（ディレクトリの実体のパスで
  始まる）を配り、設定を変えない SIGHUP も通る」を足した（FreeBSD は capability mode の中で確かめる）。

リンクの形ごとの結論（`link_shapes_resolve_beneath_the_root_only` の表。「fd」は fd からリンクを解決する経路、「断る」は
ルートの外へ出る〈`LeavesRoot`: 要求は 404、1 つのファイルのルートの名前なら読み込みの設定の誤り〉）:

| 形（例） | Linux（`openat2`） | OpenBSD・NetBSD・macOS・`openat2` の無い Linux | FreeBSD（capability mode の中と外） | 2 回目まで（unix） |
|---|---|---|---|---|
| 隣（`robots.txt -> x.txt`） | 配る（カーネル） | 配る（fd） | 配る（カーネル） | 配る |
| 下のディレクトリ（`-> sub/y.txt`） | 配る（カーネル） | 配る（fd） | 配る（カーネル） | 配る |
| 連なり（`c1 -> c2 -> c3.txt -> x.txt`） | 配る（カーネル） | 配る（fd） | 配る（カーネル） | 配る |
| ConfigMap（`robots.txt -> ..data/robots.txt`・`..data -> ..ts1`） | 配る（カーネル） | 配る（fd） | 配る（カーネル） | 配る |
| ルートの中の `..`（`sub/up.txt -> ../x.txt`） | 配る（カーネル） | 配る（fd） | 配る（カーネル） | 配る |
| 外へ出る `..`（`-> ../outside/secret.txt`） | 断る（`EXDEV` → fd） | 断る（fd） | 断る（`ENOTCAPABLE` → fd） | 断る |
| 出て戻る `..`（`-> ../root/x.txt`） | 断る（`EXDEV` → fd） | 断る（fd） | 断る（`ENOTCAPABLE` → fd） | **配った** |
| 中を指す絶対（`-> <ルートの実体>/x.txt`） | 配る（`EXDEV` → fd） | 配る（fd） | 配る（`ENOTCAPABLE` → fd） | 配った（capability mode の中は **404**） |
| ルートそのものを指す絶対の下（`abs_root/sub/z.txt`） | 配る（`EXDEV` → fd） | 配る（fd） | 配る（`ENOTCAPABLE` → fd） | 配った（同上） |
| 別名の絶対（`/var/...` で実体は `/private/var/...`・設定の `path` の途中のリンクを通るパス） | 断る | 断る | 断る | **配った** |
| 外の絶対（`-> /…/outside/secret.txt`） | 断る | 断る | 断る | 断る |
| 文字列だけが前置きの絶対（`-> <ルート>x/secret.txt`） | 断る | 断る | 断る | 断る |
| `..` を含む絶対（`-> <ルート>/../outside/secret.txt`） | 断る | 断る | 断る | 断る |
| ループ・自分を指す | 404（`ELOOP`。カーネルの `ELOOP` → fd） | 404（`ELOOP`） | 404 | 404 |
| 先の無いリンク | 404（無い） | 404（無い） | 404（無い） | 404 |
| ディレクトリへのリンク（`dir_link -> sub`・`dir_link/`・`dir_link/z.txt`） | ディレクトリ・中のファイル | 同じ（fd） | 同じ | 同じ |
| 先が `/` で終わる（`-> sub/`・`-> <ルート>/sub/`） | ディレクトリ（中のファイルも配る） | 同じ（fd） | 同じ | 同じ |
| 先が `/` で終わるファイル（`-> <ルート>/x.txt/`）・ファイルの名前に `/` を付けた要求（`x.txt/`） | 断る（`ENOTDIR`） | 断る | 断る | 断る |
| 先が `/.` で終わる（`-> <ルート>/sub/.`・その下・`-> <ルート>/x.txt/.`・`-> x.txt/.`。4 回目の R4-4） | ディレクトリ・中のファイル、ファイルなら断る（`ENOTDIR`） | 同じ | 同じ | 断る（3 回目の fd の経路は、絶対の先のファイルを **配った**。`Path` が最後の `.` を落とした） |
| 解決の途中で、開いた段の下の名前を外へのリンクに替える | 外を開かない | 外を開かない | 外を開かない | 外を開かない |
| ルートを名前ごと差し替える（`www` → `www.x`・新しい `www`） | 開いた（古い）ディレクトリのリンクを読む | 同じ | 同じ | **新しい `www` のリンクを読んで古いディレクトリの別のファイルを配った** |

ディレクトリ（とディレクトリへのリンク）は、ディレクトリのルートでは索引へ回り、1 つのファイルのルートでは 404（R3-C）。
Windows は変えていない（B-623: パスを正規化してルートの下か比べてから名前で開く。出て戻る `..`・別名の絶対リンクも、正規化の
結果が中なら配る）。

### R3-B: ファイルシステムの根の直下の 1 つのファイルのルート（見直しの single-file-containment-2）

- 事象: 2 回目で、OS のサンドボックス（OpenBSD の unveil・macOS の Seatbelt・FreeBSD の capability mode）の下の 1 つのファイルの
  ルートは、ファイルを置いたディレクトリを読ませるようにした。`path = "/robots.txt"`（`/./robots.txt`・`/` へのリンクの下の
  名前・作業ディレクトリが `/` の裸の名前も）だと、そのディレクトリは `/`（全体）になる（`static_route_scope` が `/` を返し、
  FreeBSD は `/` の fd を起動時の静的配信の表に入れた。capability mode の中では、どの絶対パスも「登録したルートの下」になる）。
- 修正: unveil・Seatbelt・Capsicum（`enable_capsicum` か `capsicum_capability_mode`。4 回目の R4-5 で `capsicum_capability_mode`
  だけに直した）を使うとき、その形は設定の誤り
  （`config::validate::single_file_route_in_filesystem_root`。メッセージは、ファイルをディレクトリへ移すか `mode = "memory"`
  を使うよう示す）。比べる前に親を解決する（`cache::root::file_root_dir_is_filesystem_root`。解決できなければ字句で）。
  守りの二重化として、`static_route_scope` は `/` を返さず（ファイルそのものを返す）、FreeBSD の起動時の表は `/` を登録しない
  （警告）。capability mode の中のリロードはパスを解決できないので検査を飛ばす（根は登録しないので、そこへのルートは「起動時に
  登録したルートの下に無い」で断られる）。文書: `security.md`（英日）の 6 節、`routing.md`（英日）、`examples/config.toml`
  （`enable_unveil` と File のルートの例）、F-339 の (3)。
- 試験: 単体 `config::sandbox_paths::tests::single_file_scope_is_never_the_filesystem_root`（`/x`・`/./x`・`/` へのリンクの下）、
  `config::validate::r3b_single_file_root_tests`（同じ 3 つは誤り、`mode = "memory"`・ディレクトリのルート・根でないディレクトリ・
  サンドボックスの無い設定は通る）。

### R3-C: 1 つのファイルのルートは通常のファイルだけを配る

- 事象: 名前がディレクトリ（またはディレクトリへのリンク）に替わると、HTTP/1.1・HTTP/2・HTTP/3 とも索引の処理へ回り、
  そのディレクトリの `index.html` を 200 で返した（2 回目の木の `routing.md` からは「ディレクトリなら 404」の文を落としていた）。
- 修正: `proxy::sendfile`（HTTP/1.1）・`proxy::h2`・`http3_server::request_task` で、ディレクトリのルートでないのに通常の
  ファイルでなければ 404（索引へ回らない）。分けるのはディレクトリだったときの冷たい腕の中だけ（索引を引くのはディレクトリの
  ルートのときだけで、索引が無いときの 403 の所で 1 つのファイルのルートなら 404 を選ぶ）。ファイルの経路の分岐・待ちの段は
  2 回目と同じ。`routing.md`（英日）に文を戻した。
- 試験: 自己完結型 E2E `b621_single_file_route_serves_only_a_regular_file`（どの unix でも。全プロトコル。名前をサブディレクトリへの
  リンクにする → 404、名前を `index.html` を持つディレクトリに替える → 404、ファイルへ戻す → 200）。

### R3-D: 細かい指摘

- 裸の名前: `path = "robots.txt"` の 1 つのファイルのルートのディレクトリは `.` で、
  capability mode の中のリロードの「起動時に登録したルートの下か」（`Path::starts_with`）は `robots.txt` を `.` の下と見ず、
  そのルートを含むリロードを断った。`cache::root::path_below`（`.` の下に `./` の無い相対パスも入れる。`..` で始まるものは
  入れない）を `is_registered_static_root`・`open_dir_below_startup_root`・`with_resolved_root` で使う。単体
  `cache::root::tests::bare_relative_name_is_below_the_current_directory`。FreeBSD のゲストの security-e2e の single-file に、
  作業ディレクトリの下の `bare.txt` のルートを起動と SIGHUP の設定に入れた。
- `LOCAL_PINS`（ワーカーごとの写し）のコメント: 古い写しを手放すのは (1) そのスロットの次のミス（版が変わっていれば写し直す）
  か (2) 次のアイドル点で、それまでスロットごとに退いたディレクトリの fd を高々 1 つ持つ、と書いた。安くて正確な直し方
  （世代が変わったときに手放す）は無かった（監視の付け替えは世代を変えない）のでコードは変えていない。
- `run_held_request`（見直しの watch-reload-platforms-1）: 2 つの要求を送った後に 300 ms 待ってからリロードしていた（遅い機械では
  リロードの後に経路を選ぶことがあった）。要求に `Expect: 100-continue` を付け、veil がルートを選んで検査を通した後に返す
  `100 Continue` を受け取るまで待つ（受け取った時には行き先のルートが決まっている）。
- NetBSD の `/veil-sec-e2e`（chroot の外に張るリンク）: 全部を回したときの最後でしか消していなかった（single-file だけ・途中の
  `exit` では残った）。張った直後に `trap 'rm -f "$DATA"' EXIT`（INT・TERM・HUP は `exit`）にした。

### seccomp: x86_64 の許可リストに `readlinkat` を足す（コーディネータの決定 2026-12-13）

- fd からリンクを解決する経路は、ディレクトリの fd に `openat`・`newfstatat`・`readlinkat` を出す。x86_64 の 2 つの表には
  `readlink`（89）と `newfstatat`（262）はあり、`readlinkat`（267）が無かった（`strict` ではプロセスが `SIGSYS` で落ち、
  `filter` では `EPERM` で 404）。aarch64 の表は `readlinkat`（78）・`fstatat`（79）を前から許していた。
- 新しい能力を足さない理由: `readlinkat` が返すのはリンクの先の文字列だけで、`readlink`（89。どの絶対パスのリンクも読める）が
  既に許す情報の、ディレクトリの fd を起点にした形。ファイルを開く・書く能力は増えない（`openat` と `newfstatat` は前から
  許す）。Landlock はリンクの読み取りを制限しないので、`readlink` と同じ扱い。この経路のためにほかの syscall は足していない。
- 89 は残し、コメントを「設定の読み込み・ルートのディレクトリを開くときの `canonicalize`。ルートの下のリンクは 267」に直した。

| 写し | 以前 | この変更 |
|---|---|---|
| `src/security.rs` x86_64 io_uring の表 | `readlinkat` 無し（`readlink` 89・`newfstatat` 262 はある） | 267 を足した |
| `src/security.rs` x86_64 epoll の表 | 同じ | 267 を足した |
| `src/security.rs` aarch64 io_uring・epoll の表 | `readlinkat` 78・`fstatat` 79 を許す | コメントだけ |
| `test_allowed_syscalls_match_libc_numbers` | 無し | `readlinkat`・`newfstatat` を `libc::SYS_*` で確かめる |
| `docker/assets/security/seccomp.json`・`seccomp-epoll.json` | `readlink`・`readlinkat`・`newfstatat` を許す | 変えない |
| `SYSTEMD_SYSCALL_FILTER`・`contrib/systemd/veil.service`（注釈のみ） | `@system-service`（`@file-system` が `readlinkat`・`newfstatat` を含む） | 変えない |
| `packaging/`（`defaults/security/*.toml`・`container/config.toml`） | 表を持たない（veil の `seccomp_mode = "filter"` を選ぶだけ） | 変えない |
| `deploy/`（Kubernetes・Helm） | `RuntimeDefault`（コンテナ実行環境の既定のプロファイル。`readlinkat` を許す） | 変えない |
| `docs/guide/security.md`（英日）の `openat2` の注 | — | ルートの下のリンクを `newfstatat`・`readlinkat` で解決すること、独自のプロファイルに無いときの結果を書いた |

- ほかの OS のサンドボックス（コードを読んで確かめた）: OpenBSD の pledge は `readlinkat`・`fstatat` を `rpath`（veil の
  `stdio rpath wpath cpath inet dns flock unix` にある）で許し、unveil は読ませるディレクトリの下のリンクを読ませる。FreeBSD の
  capability mode は `openat`・`fstatat`・`readlinkat` を許し、起点の fd に要るのは `CAP_LOOKUP`（`readlinkat`・namei）、
  `CAP_FSTATAT` = `CAP_FSTAT | CAP_LOOKUP`（`fstatat`）、`CAP_LOOKUP` と `CAP_READ`（`openat`）で、どれも
  `limit_static_dir_rights` の内（`openat` で開いた配下の fd も同じ権利を受け継ぐ）。名前は 1 つずつで `..` も絶対パスも
  `*at()` へ渡さないので、capability mode が断る形を作らない。macOS の Seatbelt はプロファイルが `file-read-metadata` を
  全体に許し（リンクの読み取りはこれ）、ルートの下は `file-read*` の `subpath`。
- 試験: 自己完結型 E2E `b621_absolute_link_inside_the_root_is_served_under_seccomp`（Linux。`seccomp_mode = "strict"` と
  `"filter"` のそれぞれで、名前がルートの中を指す絶対リンクの 1 つのファイルのルートと、ディレクトリのルートの途中の段・
  最後の段の絶対リンクを、キャッシュ無しで各 3 回。プロセスが生きていて 200 を返すこと）。`docs/dev/security-and-ops.md` に、
  許可リストを変える変更はチケットに能力を足さない理由を書き、写しを全部同じ変更で揃える、と書いた。

### 3 回目の直したことの試験が直す前の木で落ちること（aofish の WSL2、`full`）

新しい試験を 2 回目の木（7b39bc56 に 2 回目を当てたもの）に当てて回した。seccomp の試験は、3 回目の木から x86_64 の 2 つの表の
267 だけを外した木で回した。

| 試験 | 直す前の失敗 |
|---|---|
| `cache::resolve::tests::link_shapes_resolve_beneath_the_root_only` | `.. leaving and coming back ("esc_back.txt") via open_file: want Refused, got Ok("x")`（表の中で最初に落ちた行） |
| `cache::resolve::tests::replaced_directory_never_serves_another_file_of_the_old_directory` | `robots.txt via open_file after the directory was replaced: Ok("old-secret") (want the old directory's own link target)` |
| `config::sandbox_paths::tests::single_file_scope_is_never_the_filesystem_root` | `/veil-no-such-file.txt: the sandbox scope "/" is the filesystem root` |
| `b621_single_file_route_serves_only_a_regular_file` | `the name links to a subdirectory: H1 served a directory index (200 "index-of-sub") for a single-file route` |
| `b621_absolute_link_inside_the_root_is_served_under_seccomp` | `strict: veil exited (Some(ExitStatus(unix_wait_status(159)))) while serving /robots.txt through an absolute link (round 0)`（159 = 128 + `SIGSYS`。`strict` で落ちたので `filter` の段まで進まない） |

直す前の木に当てられないもの: `component_swapped_for_a_link_mid_walk_never_leaves_the_root`・`link_expansions_are_bounded`
（fd の経路と試験の掛け金が 2 回目の木に無い。同じ形の 2 回目の経路の結論は表の試験が見る）、`r3a_single_file_agreement_tests`
と `r3b_single_file_root_tests`（新しい関数）、裸の名前（capability mode の中でだけ起きる。単体は `path_below` そのもの）、
`run_held_request` の待ち（時間に依る競合。落ちる木を作れない）、NetBSD の `trap`（台本を読んで確かめた）。

### 3 回目の確かめ（2026-12-13、aofish の WSL2〈Linux 6.6〉）

aofish で回したのは次だけ（全部の行列はコーディネータが GitHub の ci.yml・nightly〈自己完結型 E2E の全部を含む〉・bindings.yml
と BSD のゲストで回す）。木は 7b39bc56 に 3 回目までを当てたもの。

- `cargo fmt --all -- --check`: 最初の木は差分があった（`resolve.rs` の `use` の位置と表の行の折り返しなど）→ 当てた。
  当てた後の木で成功。
- `cargo clippy --all-targets -- -D warnings`（`full`・`full,epoll`）: 最初の木は `config::validate` の試験のフィクスチャの
  `std::fs::write`（`disallowed_methods`）で落ちた → 試験のモジュールに理由付きの allow を付けた。直した木で両方成功。
  R3-C を冷たい腕の中へ移した後の木（最終の木・下の計測の木）でも fmt・clippy（`full`・`full,epoll`）とも成功。
- `cargo test --lib --features full -- cache:: static_response:: config:: security::`: 423 件通った。`full,epoll` の
  `security:: cache::resolve:: config::loaded::r3a`: 59 件通った（epoll の表の `test_allowed_syscalls_match_libc_numbers` を含む）。
  単体と下の繰り返しの単体は最初の木で回した（fmt を当てた後）。最終の木との差は、単体の対象のモジュールでは fmt の折り返しと
  試験のモジュールの allow 1 つだけで、ほかは要求の経路の R3-C の置き場所（`proxy::sendfile`・`proxy::h2`・
  `http3_server::request_task`。単体の対象の外で、上と下の自己完結型 E2E が見る）。
- feature を絞ったビルド（main の B-607 の規則。3 回目の試験が feature に依らないことの確かめ）: 最終の木で
  `cargo test --lib --no-default-features -- cache::resolve:: cache::root:: config::loaded::r3a config::validate::r3b
  config::sandbox_paths:: test_allowed_syscalls_match_libc_numbers` が 29 件通った（設定を組む試験は `toml` から型を作って
  検査の関数を直接呼ぶので、平文のリスナーの `http2` の前提は無い）。
- `cargo test --test standalone_e2e -- static_root_reload_tests::`（`full`・`full,epoll`）: どちらも 30 件通った（2 回目の 28 件と、
  `b621_single_file_route_serves_only_a_regular_file`・`b621_absolute_link_inside_the_root_is_served_under_seccomp`）。
  最終の木でも両方 30 件通った。
- 繰り返し 20 回（`full`・`full,epoll` のそれぞれ）: 自己完結型 E2E `b621_`・`b595_`（1 回 12 件。新しい 2 つと、`Expect` で待つ
  ようにした `b621_held_request_of_a_removed_route_opens_only_beneath_its_own_root` を含む）20 回通った。単体 `cache::root::`・
  `cache::watch::`・`cache::resolve::`・`a_result_made_while_the_root_was_retired`・`config::loaded::r3a`・`config::sandbox_paths::`・
  `config::validate::r3b`・`test_allowed_syscalls_match_libc_numbers`（1 回 40 件）20 回通った。
  最終の木で、`b621_single_file_route*`・`b621_held_request*`（1 回 4 件）を両方で 20 回通した。
- security-e2e の台本の single-file の段を Linux で空回し（`openbsd` の経路。unveil・pledge は Linux では警告だけで無視される
  ので `unveil was not locked` の FAIL は期待どおり）: `serve`・`bare`・`reload`・`sibling`・`outside=404`・`back`・`absolute`・
  `absolute-reload` が全部 ok。capability mode と unveil の中での確かめはゲストに任せた。
- GitHub に任せたもの: `--no-default-features`・mesh の clippy、`cargo doc`（`-D warnings`）、単体・統合・proptest の全部、
  自己完結型 E2E の全部（nightly の F-365 のジョブ。aofish では上のこのチケットの試験のファイルだけ）、Windows・macOS の nightly、
  bindings。BSD の 3 つのゲスト（ビルド・試験・security-e2e。FreeBSD の capability mode・OpenBSD の unveil の中の single-file の
  (v) と `bare.txt`、NetBSD の `trap`）はコーディネータが回す。

### 3 回目の要求あたりのシステムコール（Linux。2 回目と同じ方法で計測。aofish、リリースビルド）

libc の関数を差し替える共有ライブラリを `LD_PRELOAD` して数え、要求の数で割った（HTTP/1.1 は wrk 3 秒、HTTP/2 は h2load 2 万要求、
`3B` のファイル、全部 2xx）。ルートは、ディレクトリのルートの中の絶対リンク（`www/abs.html -> <実体>/www/3b.html`）と、名前が
絶対リンクの 1 つのファイルのルート（`solo/abs.txt -> <実体>/solo/solo.txt`）。io_uring・epoll とも同じ値。

| 経路 | 2 回目 | 3 回目 |
|---|---|---|
| リンクの無い名前（ディレクトリのルート・1 つのファイルのルート、h1・h2）・キャッシュ無し | 3（`openat2`・`statx`・`F_SETFL`） | 3（同じ） |
| ルートの中を指す絶対リンク・h1・キャッシュ無し | 7: ワーカーの `openat2`（`RESOLVE_CACHED`。`EXDEV`）、offload の `openat2`（`EXDEV`）・`realpath`（中で段ごとに `readlink` を出す。libc の中なので数えていない）・`openat`・`statx`・`F_GETFL`・`F_SETFL` | 9: ワーカーの `openat2`（`EXDEV`）、offload の `openat2`（`EXDEV`）・`openat`（名前。`ELOOP`）・`fstatat`・`readlinkat`・`openat`（先）・`statx`・`F_GETFL`・`F_SETFL` |
| 同じ・h2 | 8（h1 と同じ ＋ `statx` 1） | 10（同じ） |
| キャッシュあり（全部の経路） | 0 | 0 |

- 3 回目の数は出す syscall の全部（libc の中で隠れたものは無い）。2 回目の `realpath` は、ルートの実体のパス（この計測では 6 段）の
  段ごとに `readlink` を出していたので、実際の syscall は 2 回目の方が多い。fd の経路は、リンク 1 本につき 3（`openat` の断り・
  `fstatat`・`readlinkat`）、途中の段のディレクトリ 1 つにつき `openat` 1 を足す。リンクの無い名前と、カーネルが中で解決する相対
  リンク（`openat2` が通す）は fd の経路を通らない。

### 3 回目の計測（2026-12-14、aofish の WSL2、最終の木）

`tools/perf/proxy_ab.py`（`insn_per_req`）、交互に 5 ラウンド。リリースビルド（`--release`）の基点は 2 回目の木のバイナリ（`bin2/new-*`）。A/A は基点どうし
（同じバイナリの写し。2 回目の A/A〈別に作った同じ版〉と違い、ビルドの揺れは含まない）。表は命令数の new/base の中央値（括弧は A/A）。

| 行 | io_uring・キャッシュあり | io_uring・キャッシュ無し | epoll・キャッシュあり | epoll・キャッシュ無し |
|---|---|---|---|---|
| `h1_file_3b` | 1.0011（1.0006） | 1.0009（0.9990） | 0.9995（0.9994） | 0.9977（1.0000） |
| `h2_file_3b` | 1.0008（1.0002） | 1.0011（0.9992） | 1.0008（1.0023） | 1.0003（0.9995） |
| `h3_file_3b` | **1.0031**（0.9998） | **1.0031**（0.9983） | 1.0007（0.9998） | 1.0005（1.0002） |
| `h1_file_54k` | 1.0016（1.0018） | 1.0003（1.0004） | 1.0029（0.9974） | 0.9998（0.9998） |
| `h2_file_54k` | 0.9999（0.9993） | 1.0011（1.0003） | 1.0008（1.0002） | 0.9996（0.9996） |
| `h3_file_54k` | 1.0002（0.9998） | 1.0000（1.0004） | 0.9985（1.0011） | 1.0007（0.9993） |
| `h1_proxy_3b` | 0.9998（0.9972） | 1.0002（1.0020） | 0.9986（1.0005） | 0.9978（0.9990） |

- リリースビルドで A/A の幅を超えたのは io_uring の `h3_file_3b` だけ（+0.31%、約 110 命令。キャッシュあり・無しとも）。
  要求の経路のコードの差ではない: 3 回目で HTTP/3 の要求の経路に足したのは `Some(Directory)` の冷たい腕の中（R3-C）だけで、
  キャッシュに当たる経路・ファイルを開く経路のコードは 2 回目と同じ。R3-C を HTTP/2・HTTP/3 から外した木でも
  +0.22%（キャッシュあり）・+0.23%（キャッシュ無し）、R3-C を外の `None` の腕へ寄せた木でも +0.24%・+0.19%
  だった（どれもリリースビルド。基点・ラウンドは同じ）。
- 配布のプロファイル（`--profile dist`: fat LTO・`codegen-units = 1`）で、2 回目の木と最終の木を io_uring でビルドして比べた
  （3B の 4 行、A/A は 2 回目の dist の写しどうし）:

| 行（dist・io_uring） | キャッシュあり | キャッシュ無し |
|---|---|---|
| `h1_file_3b` | 0.9994（1.0003） | 0.9992（0.9991） |
| `h2_file_3b` | 1.0003（1.0002） | 1.0006（0.9999） |
| `h3_file_3b` | 1.0010（0.9982） | 0.9992（1.0009） |
| `h1_proxy_3b` | 0.9983（1.0009） | 1.0015（1.0007） |

  配布のバイナリでは全部の行が A/A の幅（±0.2%）の中。リリースビルドの `h3_file_3b` の差は、cargo 既定の `[profile.release]`
  （`codegen-units = 16`）のコード生成単位の分け方が、変えたモジュール（`cache::resolve` など）に引かれて HTTP/3 の経路の
  インライン化・配置を変えたもの、と見る（同じソースの dist では消える）。
- システムコールは上の表（リンクの無い名前・キャッシュに当たる経路は 2 回目と同じ。増えるのはルートの中を指す絶対リンクを
  fd から解決する offload の中だけ）。

## 4 回目（2026-12-14。3 回目の木の見直しの指摘と、FreeBSD のゲストの結果）

### R4-1: capability mode の外の FreeBSD で、起動する設定がリロードで断られた（止める指摘）

- 事象: 3 回目で、capsicum の `open_static_ro`・`stat_static` は `O_RESOLVE_BENEATH` が `ENOTCAPABLE` で断ったものを、
  capability mode の外でも fd からリンクを解決する経路で確かめ直した（`retry_outside_capmode` を消した）。この 2 つは設定の
  読み込み（`loaded.rs` の `is_dir`・`mode = "memory"` の読み込み、`static_response.rs` の事前圧縮の兄弟）が使い、起動時の
  静的配信のディレクトリの表（`init_static_dirfds`）は capability mode を使わない FreeBSD のプロセスでも作るので、リロードは
  毎回この経路を通った（起動の読み込みは表を作る前なので絶対パス）。ルートのディレクトリの外へのリンクを含む、起動する設定が
  SIGHUP で断られた: ディレクトリのルート `/var/www` と、`/etc/veil/maintenance.html` へのリンクの `mode = "memory"` のルート
  `/var/www/maintenance.html` の組（変えていないリロードが断られる）、最後の段が別の場所へのリンクのディレクトリのルートを
  足すリロード。外へのリンクの事前圧縮の兄弟は黙って落ちた。
  FreeBSD のゲスト（3 回目の木、capability mode の外）では、自己完結型 E2E
  `b621_single_file_route_whose_link_leaves_its_directory_is_a_config_error` が落ちた: 外へ付け替えた後のリロードは断られるが、
  1 つのファイルのルートの検査より先に `is_dir`（`stat_static` → `ENOTCAPABLE` → fd の経路 → `LeavesRoot`）が
  `Failed to access file '…/site/robots.txt': the path resolves outside of the static root` で断り、起動のときのメッセージ
  （`outside the directory that holds it`）が出なかった。
- 修正: fd の経路の結論は capability mode の中でだけ使う。外では `retry_outside_capmode`（2 回目までと同じ）が `None` を返し、
  呼び出し側が絶対パスで読む（起動と同じ）。上の試験の形は、`is_dir` が絶対パスの `metadata` で通り、`sendfile` の腕の
  `check_file_route_stays_in_its_directory` が起動と同じメッセージで断る（`RootDir::open` はパスで開き、名前は
  `O_RESOLVE_BENEATH` → `ENOTCAPABLE` → fd の経路 → `LeavesRoot`）。
- capability mode の中（ルートの外は読めないので断るのは 3 回目のまま）で運用者に見せるメッセージも起動と揃えた:
  `config::validate::file_route_path_exists` は登録したディレクトリの外へ出るリンクを「ある」とし（以前は「無い」として
  `File/directory not found` で断った）、ルートを組み立てる `is_dir` が `LeavesRoot` を受けたら
  `capability_mode_leaves_error` が、`mode = "memory"` でなければ 1 つのファイルのルートの検査の誤り（起動と同じ
  `outside the directory that holds it`）を返す。それ以外（名前はファイルのあるディレクトリの中にとどまるが、登録した
  ディレクトリの外になるもの・`mode = "memory"`）は「capability mode のリロードは起動時に開いたディレクトリの下だけを開く。
  再起動で配る」のメッセージ。security-e2e の single-file に「(iv) の外を指したままの SIGHUP は断られ、起動と同じ 1 つの
  ファイルのルートのメッセージを出し、動いている設定のまま 404」を足した（OpenBSD の unveil・FreeBSD の capability mode の中）。
- 試験: 自己完結型 E2E `b621_a_reload_accepts_links_out_of_a_route_that_startup_accepts`（どの unix でも。全プロトコル。
  上の組の起動・変えていない SIGHUP・`/ext/*`〈最後の段が別のディレクトリへのリンク〉を足す SIGHUP の後に、メモリの
  ファイルと外へのリンクの兄弟〈`Content-Encoding: br`〉・ディレクトリのルート・足したルートを配る）。ほかの OS は前から通る
  （表が無い）ので、これは FreeBSD のための固定で、FreeBSD のゲストの自己完結型 E2E（capability mode の外）が回す。
  security-e2e のゲストは capability mode の中だけを回し、そこではこの形はリロードの誤りが正しいので足していない。

### R4-2: 裸の名前の `.` が、後に書いたディレクトリのルートの下を取った

- 事象: `cache::root::path_below` は `.` を全部の裸の相対パスの上と見なし、`init_static_dirfds` は `components().count()`
  の多い順に並べた（`.` も 1 と数える）。`path = "robots.txt"`（`.` を登録する）を、作業ディレクトリの外へのリンクの
  ディレクトリのルート `path = "www"` より先に書くと、同じ数で書いた順のまま並び、capability mode の中の変えていない
  リロードが `www` の下を `.` の下に開いてルートの外として断った。
- 修正: `cache::root::most_specific_root`（含むもののうち名前の段〈`Normal`〉の数が最も多いもの。`.` は 0 で最後の手段。
  同じなら先のもの）を `with_resolved_root`・`open_dir_below_startup_root`・`is_registered_static_root` で使い、表も
  `root_specificity` の順に並べる。
- 試験: 単体 `cache::root::tests::the_most_specific_registered_root_wins_and_dot_is_the_last_resort`（`.` と `www` の両方の
  並び、入れ子の絶対のルートの 3 つの並び）。

### R4-3: capability mode の中でリロードが開いたルートの実体のパス

- 事象: capability mode の中でリロードが足したルートは `open_dir_below_startup_root` が起動時のルートの下に開き、ルートの
  「正規化したパス」は起動時のルートの実体のパスに設定に書いた残りを字句のままつないだものだった。3 回目からはこれを
  ルートの中を指す絶対リンクの前置きに使うので、途中のリンク（`current -> releases/7`）を通るルートは、実体のパス
  （`.../releases/7/...`）で書いた絶対リンクを断り、読み込みの誤りのメッセージも違う前置き（`.../current`）を示した。
- 修正（指示の (a)）: `cache::resolve::resolve_dir_beneath(root_fd, canonical, rel)`。ディレクトリを fd からリンクを解決する
  経路で開き、実際にたどった名前（リンクを展開した後の、ルートから開いた段の名前。`..` で戻り、絶対の先でやり直す）を返す。
  `open_dir_below_startup_root` はこれで開き（以前の `O_RESOLVE_BENEATH` の `openat` の代わり。起動時のルートの中を指す
  絶対リンクも途中でたどる）、実体のパスを起動時のルートの実体のパスにその名前をつないだものにする。名前を覚えるのは
  `Trail` で、要求の経路（`resolve_beneath`）は何もしない `()` を渡す（要求の経路の命令は変わらない。下の確かめ）。
  「ログ用」と書いていた文書のコメント（`STATIC_DIRS`・`open_dir_below_startup_root`・`RootDir` の `canonical`）を直した。
- 試験: 単体 `cache::resolve::tests::dir_resolution_returns_the_real_names_it_opened`（Linux でも回る: 相対・絶対・最後の段・
  連なり・`..` を含む名前で、返す名前を起動時のルートにつないだものが `canonicalize` と同じ。ファイルは `ENOTDIR`、外は
  `LeavesRoot`）。FreeBSD の `inner_root_tests` もこの関数で開く。security-e2e の FreeBSD の F-178 の段に「5. `www/cur ->
  rel/7` を通るルートを足すリロードが通り、実体のパスで書いた中を指す絶対リンク（`abs.html`）も配る」を足した。

### R4-4: 絶対の先が `/.` で終わるとき、ディレクトリを求めなかった

- 事象: `strip_root`（`Path::strip_prefix`）は最後の `.` を落とすので、`l -> <ルート>/x.txt/.` は `x.txt` を開いて配った
  （相対の `x.txt/.` とカーネルは `ENOTDIR`）。
- 修正: 先が `/` か `/.` で終わるとき `/` を残す。リンクの形の表に `/.` の行と、ルートの別名を通る絶対リンクの行を足した
  （上の表と `link_shapes_resolve_beneath_the_root_only`）。

### R4-5: `enable_capsicum` だけの設定を、根の直下の 1 つのファイルのルートで断った

- 修正: FreeBSD は `cap_enter` を決めるのと同じ `capsicum_capability_mode` だけを見る（メッセージも
  `capsicum_capability_mode = true`）。`entry.rs` の「根の直下なので capability mode のために登録しない」の警告も、
  capability mode を使うときだけ出す（根はいつも登録しない）。単体
  `config::validate::r3b_single_file_root_tests::only_capability_mode_limits_static_files_on_freebsd`（FreeBSD では
  `enable_capsicum` だけなら通り、`capsicum_capability_mode` なら誤り。ほかの OS はどちらも対象外）。文書: `routing.md`・
  `security.md`（英日）、`examples/config.toml`、F-339 の (3)。

### R4-6: security-e2e の SIGHUP の成否

- (ii)・(v) と新しい段 5 は `hup_check`（送る前の成功・失敗の行の数を控え、どちらかが増えるまで最大 20 秒待つ。成功が増え、
  失敗が増えていなければ通る）で見る。以前は 3 秒待って失敗の行の数だけを見た（遅いリロードは、前の設定のままの応答で
  通ってしまう）。

### R4-7〜R4-10

- R4-7: `routing.md`（英日）の capability mode の項の「（前の項目）」を「上の『ルートのディレクトリの下のリンク』の項目」に、
  「どの OS でも」を「どの Unix の OS でも」（Windows の項目を指す）に直した。
- R4-8: `cargo doc`（`-D warnings`、`--no-default-features --features full,api`）が落ちた 2 つ（`resolve.rs` のモジュールの文書の
  `` [`resolve_beneath`] ``〈`mod unix` の中で届かない〉、公開の `is_leaves_root` から非公開の `leaves_root` へのリンク）を
  リンクでない書き方にした。2・3 回目に足したほかの内部リンクは届く・公開範囲の狭くない項目を指す（確かめた）。FreeBSD の
  `open_static_ro`・`stat_static`（公開）から非公開の `retry_outside_capmode` へのリンクも作らない。
- R4-9: `config::sandbox_paths::static_route_scope` を `cfg(any(openbsd, macos, all(test, unix)))` にした（呼ぶ試験は unix
  だけ。Windows の clippy が使われない関数で落ちた）。2・3 回目に足した・`cfg` を変えた試験用の項目をほかに確かめた
  （`get_or_compress_key`・`AFTER_STEP`・`open_walk`/`open_resolved`・`walk_or_resolve`/`walk`・`path_below`・
  `r3a`/`r3b` の試験）: 呼ぶ試験と同じ条件。4 回目に足した `most_specific_root`・`root_specificity`・`resolve_dir_beneath`・
  `open_dir_resolved` も、呼ぶ試験（`cfg(test)`・`cfg(unix)`）と同じ条件。
- R4-10: macOS の nightly で `cache::static_file::tests::a_route_never_opens_outside_its_own_root` が落ちた（一時ディレクトリの
  別名のパス `/var/...` で中を指す絶対リンクを書いた。実体は `/private/var/...`）。実体のパスで書き、別名を通る絶対リンクは
  断ることを足した。ほかの試験・台本の絶対リンクの作り方は確かめた（実体のパス・`pwd -P`）。`docs/dev/workflow-and-testing.md`
  に規則を足した。

### B-681（別のチケット。試験の側だけ）

- FreeBSD のゲストで 3 回目の木の `cargo test --lib` が 1 時間止まった。capsicum の単体試験
  `log_file_dir_opens_the_next_day_file_in_capability_mode` の fork した子が、ほかの試験のスレッドが fork の瞬間に持っていた
  `LOG_FILE_DIRS` の錠で永久に待ち、親が上限なしに `waitpid` していた。このチケットの変更が起こしたものではない（B-344 の
  試験の形）ので B-681 に分けた。fork の間その錠を持ち、fork する 5 か所の待ちを `security::wait_forked_child`（60 秒で
  SIGKILL して失敗）にした。規則は `docs/dev/workflow-and-testing.md`。

### 4 回目で確かめたこと

- 直す前（aofish の WSL2。3 回目の木に、4 回目のリンクの形の表の行だけを足したもの）: R4-4 は
  `link_shapes_resolve_beneath_the_root_only` が `absolute target ending in /., a file ("abs_file_dot") via open_file: want
  Refused, got Ok("x")` で落ちた。R4-8 は `cargo doc`（`-D warnings`、`--no-default-features --features full,api`）が
  `unresolved link to resolve_beneath`（`src/cache/resolve.rs:15`）と `public documentation for is_leaves_root links to private
  item leaves_root`（`:47`）で落ちた。R4-1・R4-2・R4-3・R4-5 は FreeBSD、R4-10 は macOS、R4-9 は Windows に依り、Linux では
  再現できない（R4-1 は FreeBSD のゲスト、R4-9・R4-10 は nightly で落ちたもの）。
- 最終の木（aofish の WSL2。錠は手順ごと。20 回は 1 回の錠の中で回した）: `cargo fmt --check`（ずれは `wait_forked_child` の
  `cfg` の 1 か所で、直した）、clippy（`--all-targets -D warnings`。`full`・`full,epoll`）、`cargo doc`（`-D warnings`、
  `--no-deps --no-default-features --features full,api`）、単体（`cache::`・`static_response::`・`config::`・`security::`）
  `full` 426・`full,epoll` 427、自己完結型 E2E（`static_root_reload_tests::`）`full` 31・`full,epoll` 31 が通った。新しい・
  変えた単体の試験（`link_shapes_resolve_beneath_the_root_only`・`dir_resolution_returns_the_real_names_it_opened`・
  `the_most_specific_registered_root_wins_and_dot_is_the_last_resort`・`a_route_never_opens_outside_its_own_root`・
  `r3b_single_file_root_tests`・`single_file_scope_is_never_the_filesystem_root`・B-681 で待ちを変えた seccomp の試験）を
  `full`・`full,epoll` で 20 回ずつ（20/20）、`b621_a_reload_accepts_links_out_of_a_route_that_startup_accepts` を 20 回ずつ（20/20）。
  B-681 と FreeBSD の追記の前の木（1 回目の通し）でも、clippy（`--no-default-features` も）・`cargo doc`・単体
  （`--no-default-features` 30）・自己完結型 E2E が通っていた。
- security-e2e の台本の空回し（Linux。サンドボックスは効かないので、unveil の検査と F-178 の「断られるはず」の段の FAIL は
  期待どおり）: single-file の (iv) の後の SIGHUP が断られて起動と同じメッセージを出し 404 のまま（`SINGLE-FILE
  outside-reload=refused`）、F-178 の段 5 が `index.html`・`abs.html` とも 200（`RELOAD-LINKED-ROOT`）。
- 要求の経路: 4 回目に変えたのは offload の中のリンクの解決（`resolve_with` を `Trail` で一般化し、要求は何もしない `()` を
  渡す。R4-4 の条件は絶対の先のリンクを展開するときの比較 1 つ）だけ。Linux でここを通るのは、`openat2` がリンクで断った名前
  （ルートの中を指す絶対リンク・ルートの上へ出て戻る `..`）だけ。
  配布のプロファイル（`--profile dist`: fat LTO・`codegen-units = 1`、io_uring）で、3 回目の木（`r3d-uring-dist`。src は
  3 回目の写しと同じ）と最終の木を `tools/perf/proxy_ab.py` で交互に 5 ラウンド比べた（A/A は
  3 回目の dist の写しどうし）。命令数/要求の new/base の中央値（括弧は A/A）は全部 A/A の幅（±0.2%）の中。この行の名前は
  リンクを通らないので、変えた腕の命令は測っていない（見たのは、変更がほかの要求の経路のコード生成へ及んでいないこと）:

| 行（dist・io_uring） | キャッシュあり | キャッシュ無し |
|---|---|---|
| `h1_file_3b` | 1.0005（0.9999） | 1.0001（1.0014） |
| `h2_file_3b` | 0.9999（0.9995） | 0.9996（0.9996） |
| `h3_file_3b` | 0.9996（0.9991） | 1.0002（0.9989） |
| `h1_proxy_3b` | 1.0018（1.0014） | 0.9994（0.9987） |

- ゲスト・GitHub に任せたもの: FreeBSD のビルド・clippy・単体（R4-2 の表の順・R4-3 の `inner_root_tests`・R4-5・B-681 の試験を
  輪で）・自己完結型 E2E（R4-1 の 2 つ）・security-e2e（capability mode の中の段 5 と (iv) の後の SIGHUP）、OpenBSD の
  security-e2e（unveil の中の (iv) の後の SIGHUP）、macOS の単体（R4-10）・Windows の clippy（R4-9）は nightly
  （`container-security-nightly.yml` の `unit-macos`・`unit-windows`）。自己完結型 E2E は GitHub のどのジョブも回さない
  （nightly の `privileged-e2e` は root の試験だけ）ので、Linux は aofish の上の結果だけ、ほかの OS はゲストだけ。

## 5 回目（2026-12-14。4 回目の木の見直しの指摘）

### S5-1: capability mode の外のリロードが、起動時の表から答え続けた（止める指摘）

- 事象: 4 回目は、capability mode の外でも起動時の静的配信のディレクトリの表（`init_static_dirfds`。capability mode を使わない
  FreeBSD のプロセスでも作る）を引き、`O_RESOLVE_BENEATH` が `ENOTCAPABLE` で断ったものだけを `retry_outside_capmode` でパスへ
  任せた。`with_resolved_root` には capability mode の確かめが無い。表の fd は起動のときに開いたディレクトリなので、起動の後に
  リンクを付け替えると前のディレクトリから答える。起動時に `current -> releases/5`、後で `ln -sfn releases/6 current` として
  `releases/6` にだけある `humans.txt` のルートを足して SIGHUP すると、`fstatat(前の fd, "humans.txt")` が `ENOENT` で、
  リロードは再起動まで断られ続ける。`current` の下の `mode = "memory"` のファイルとその事前圧縮の兄弟は、前のリリースから
  読み直す（B-547 と同じ古い表の問題）。起動時のリリースを消すと、変えていない設定のリロードも断られる。
- 修正: 表は capability mode の中でだけ引く。`with_resolved_root` が capability mode の外では `None` を返し、設定の読み込みの
  確かめと読み込みは、起動と同じくパスで行う。`retry_outside_capmode` と、閉包の中の capability mode の確かめは消した
  （capability mode の中だけを通るので、`ENOTCAPABLE` はいつも fd からリンクを解決する経路へ回す）。FreeBSD の
  `mode = "memory"` の読み込みの誤りにも、ほかの OS と同じくパスを付けた（`access_err`）。
- 試験: 自己完結型 E2E `b621_a_reload_after_switching_current_reads_the_new_release`（どの unix でも回す。ほかの OS は前から
  通るので FreeBSD のための固定）: `current` を付け替え、付け替えた先にだけあるファイルの 1 つのファイルのルートを足して
  SIGHUP → 通る、`current` の下の `mode = "memory"` のファイルと事前圧縮の兄弟（`br`）は新しい中身、起動時のリリースを消して
  SIGHUP → 通る。security-e2e の台本に、capability mode に入らない FreeBSD（`enable_capsicum = true` だけ）で同じ手順を回す
  `cur_switch_case` を足した（台本には capability mode の外のリロードの段が無かったので、新しい段。`SEC_E2E_ONLY=current-switch`
  でこれだけ回せる）。

### S5-2: 足したルートのディレクトリを 1 段ずつたどって開いた

- 事象: 4 回目の `open_dir_below_startup_root` は、実体のパスを知るために fd の経路（`resolve_dir_beneath`）で開いた。FreeBSD
  では途中の段を `O_RDONLY` で開くので、途中に読めず検索だけ許すディレクトリ（`0711`）があると、root でないプロセス（降格した
  `www` など）では `EACCES` で開けない。3 回目までの 1 回の `openat(O_RESOLVE_BENEATH | O_DIRECTORY)` は検索の権利だけで
  通れたので、4 回目で退行した（リロードは通るが、そのルートは警告して再起動まで 404）。
- 修正: 開くのは 1 回の `openat` のまま（`open_dir_with_real_path`）。fd の経路は実体のパスを知るためだけにたどり、着いた
  ディレクトリが開いたものと同じ（`st_dev`・`st_ino`）ときだけ、実際にたどった名前をつなぐ。たどれない・違う所に着いた
  ときは、`openat` の fd のまま、実体のパスは設定に書いた残りを字句のままつなぐ（3 回目と同じ。このルートの中を指す絶対
  リンクは字句の前置きで判断するので、途中にリンクがあれば実体のパスで書いた絶対リンクは断られる。コメントに書いた）。
  `openat` が `ENOTCAPABLE` で断ったとき（途中にルートの中を指す絶対リンク・上へ出て戻る `..`）だけ、fd の経路で開いた
  ものを使う（4 回目と同じ）。
- 試験: FreeBSD の単体試験 `open_dir_with_real_path_tests`（たどる関数を差し替えて、たどれない・違う所に着いたときの字句の
  パス、`ENOTCAPABLE` のときの fd の経路、本物の `0711` のディレクトリ）。security-e2e の台本の低いポートの段（`www` へ
  降格した capability mode）に、`0711` のディレクトリの下の 1 つのファイルのルートを足して SIGHUP し、配ることを見る段を
  足した（台本で root でない利用者が動くのはこの段だけ）。

### S5-3: 外へ出るルートの断りのメッセージ

- 事象: 4 回目の `capability_mode_leaves_error` は、`mode = "memory"` でない全部のルートに、1 つのファイルのルートの検査の誤り
  （`outside the directory that holds it`・「`path` をリンクの先にせよ」）を返した。capability mode の中では先の種類が
  分からないので、最後の段が外へのリンクのディレクトリのルートにもこれを出し、従っても断られた。
- 修正: いつも capability mode の理由にする（`capability_mode_leaves_reason`: `file route path '…' leads outside the static
  directories opened at startup: …`）。`mode = "memory"` でなければ、「1 つのファイルのルートで、ファイルがそのディレクトリの
  外へ出るリンクなら、起動でも断られる」を条件つきで添える。
- 試験: 単体試験 `s5_capability_mode_leaves_message_tests`（理由の関数は `cfg(any(target_os = "freebsd", test))` で、どの OS
  でも回す。断りの形は FreeBSD で見る）。security-e2e の single-file の (iv) の後の SIGHUP は、FreeBSD ではこの断りを待つ
  （OpenBSD は前のまま起動と同じメッセージ）。

### S5-4: 外へ出るルートの断りを検証へ戻す（B-682 を分けた）

- 事象: 4 回目はこの断りをルートの組み立て（`build_backend` の `is_dir`）で返した。`load_config_without_tls` はその前に
  `init_server_header`・`init_via_header`・`apply_alt_svc_from_config` を反映するので、断った設定の値が残った。
- 修正: `check_capability_mode_reload`（グローバルな値を書き換える前の検証）が、`File` のルートの `path` を `stat_static` で
  確かめ、外へ出るものを `capability mode: <理由>; restart veil to apply this change` で断る（`capability_mode_refusal`。
  既存の断りと同じ形）。`build_backend` の腕は同じ断りを返す守りとして残した。`file_route_path_exists` のコメントも直した。
- ルートの組み立てで断るものがどれもこの 3 つの値を残す一般の問題は、これより古いので B-682 に分けた（直していない）。

### S5-5: 利用者の文書

- `docs/guide/running.md`（英・日）の再起動で反映する変更の一覧に「起動時に開いたディレクトリの外へ出るリンクを通る `File`
  ルート」を足し、ログの形（`capability mode: …; restart veil to apply this change`）を書いた。
- `docs/guide/routing.md`（英・日）: 4 回目に書いた「capability mode でなければ、リロードは起動と同じにファイルを確かめて
  読む」は S5-1 までは偽だった。S5-1 で本当になったので、付け替えた後に足したルート・メモリのファイルの例を添えた。
  capability mode の中で外へ出るルートの断りの形と、実体のパスを求められないとき（`0711`）の前置きも書いた。
  `examples/config.toml` の capsicum の注記も同じ。
- `docs/dev/security-and-ops.md` の「起動とリロードで同じ結論にする」の規則を、最終のコード（表は capability mode の中でだけ
  引く）に合わせて書き直し、足したルートを 1 回の `openat` で開く規則を足した。

### 5 回目で確かめたこと

- 直す前の形は、どれも FreeBSD のコード（`cfg(target_os = "freebsd")`）にあり、Linux では再現できない（aofish の Linux には
  起動時の表が無く、新しい自己完結型 E2E は直す前の木でも通る。FreeBSD のための固定）。S5-1 は見直しの手順（`current` の
  付け替え＋足したルート＋SIGHUP）、S5-2 は `www` へ降格したプロセスの `0711` のディレクトリ、S5-3 はディレクトリのルート
  の最後の段の外へのリンクで、FreeBSD のゲストで確かめる。
- 最終の木（aofish の WSL2。錠は手順ごと。20 回は 1 回の錠の中で回した）: `cargo fmt --check`（ずれは FreeBSD の試験の
  整形と折り返し 2 か所で、直した）、clippy（`--all-targets -D warnings`。`full`・`full,epoll`・`--no-default-features`）、
  `cargo doc`（`-D warnings`、`--no-deps --no-default-features --features full,api`）、単体（`cache::`・`static_response::`・
  `config::`・`security::`）`full` 427・`full,epoll` 428、自己完結型 E2E（`static_root_reload_tests::`）`full` 32・`full,epoll`
  32 が通った。新しい試験 `s5_capability_mode_leaves_message_tests` と `b621_a_reload_after_switching_current_reads_the_new_release`
  を `full`・`full,epoll` で 20 回ずつ（20/20）。
- security-e2e の台本の空回し（Linux。サンドボックスは効かない）: `current-switch`（FreeBSD の道。`enable_capsicum` は Linux
  では無視）は `CURRENT-SWITCH startup=ok`・`switched=ok`・`startup-release-removed=ok` で PASS。single-file（OpenBSD の道）は
  unveil の検査の FAIL だけ（期待どおり）で、(iv) の後の SIGHUP は断られて起動と同じメッセージ（`outside-reload=refused`）。
  F-178 の段までの FreeBSD の道は 4 回目と同じ（「断られるはず」の段の FAIL は期待どおり、段 5 は 200）。低いポートの段
  （root で 443 を開き `www` へ降格）の `0711` の段は、Linux では回せない（`sh -n` だけ）。
- 要求の経路: 変えていない（`with_resolved_root`・`open_dir_below_startup_root`・`check_capability_mode_reload` は設定の
  読み込みだけ。FreeBSD の capability mode の中のリロードは、足したルートごとに 1 回の `openat` と、実体のパスを知るための
  1 段ずつの `openat`・`fstat` 2 回が増える）。計測はしていない。

## 6 回目（2026-12-14。5 回目の木の見直しの指摘）

5 回目は integ/v0120-wave13e（62a1a22b）に入り、GitHub（ci・nightly〈Windows・macOS の単体と clippy〉・自己完結型 E2E の
2 つのジョブ・bindings）は通った。見直しは、capability mode の外では起動時の表をもう使わないこと、capability mode の中の
リロードが 4 回目と同じものを（前の段で）断ることを確かめ、次の 2 つを指摘した（止めるものは無し）。
S6-3 は、5 回目の NetBSD のゲストの単体試験で 1 度落ちた試験の調べ。

### S6-1: 実体のパスが分からないルートの前置き

- 事象: 5 回目の `open_dir_with_real_path` は、実体のパスを知るためのたどりが失敗したとき（途中に読めず検索だけ許す
  ディレクトリ）、起動時のディレクトリの実体のパスに設定に書いた残りを字句のままつないで前置きにした。(a) 文書と例は
  「`path` に書いたパスを使う」と書いたが、起動時のディレクトリをリンクで開いていると違う: 起動時のルート
  `/var/www/current`（→ `releases/6`）の下にリロードで `/var/www/current/private/site` を足すと、前置きは
  `/var/www/releases/6/private/site` になり、文書どおりに書いた絶対リンクは 404 か、リロードの失敗になった。(b) 残りに
  リンクがあると、字句の前置きは、次の起動（パスを正規化する）が断る絶対リンクを受け付けた: 1 つのファイルのルートでは、
  リロードが受け付けた設定で veil が起動しなくなり、ディレクトリのルートでは、再起動まで配ったリンクが再起動の後は 404 に
  なった。守る向きは「capability mode のリロードは起動が受け付けるものを断ってよいが、逆はしない」。
- 修正: 実体のパスが分からないときは、そのルートに絶対リンクの前置きを持たせない（実体のパスを空にする）。
  `cache::resolve` の `strip_root` は、FreeBSD で空の前置きなら絶対リンクを断る（空のパスはどの絶対パスの前置きにもなるので
  先に断る。`cfg(target_os = "freebsd")`）。ディレクトリのルートの絶対リンクは 404、相対リンクは今までどおりたどる。
  - 名前が絶対リンクの 1 つのファイルのルートは、リロードの検証で断る: そうしたリンクは、検証の `stat_static` が起動時の
    ディレクトリの fd から確かめるとき、カーネルの封じ込め（`AT_RESOLVE_BENEATH`）が `ENOTCAPABLE` で断り、fd の経路も
    読めないディレクトリで `EACCES` になる。この `EACCES` を `capsicum::UnreadableOnTheWay` にし、
    `check_capability_mode_reload` が `capability mode: file route path '…' goes through a link that a reload in capability
    mode cannot follow: a directory on the way can be searched but not read by this process, so veil cannot learn the real
    path there and follows only relative links that stay inside the directory (use such a relative link instead); restart veil
    to apply this change` で断る（`capability_mode_unreadable_reason`）。5 回目までは同じ形が `file_route_path_exists` で
    「無い」になり、`File/directory not found` で断られていた。`file_route_path_exists` はこれを「ある」とし、
    `build_backend` の `is_dir` の腕も同じ断りを返す（守り）。
  - 実体のパスが分からないディレクトリの 1 つのファイルのルートで、名前がそのディレクトリの外へ出る（`..` で上へ出る相対
    リンク。起動でも断られる）か、検証の後に絶対リンクへ付け替えられたときは、`check_file_route_stays_in_its_directory` が、
    実体のパスが分からないこと・相対リンクか再起動が要ることを示す誤りを返す（`single_file_link_without_real_path`。どちらかは
    見分けない。起動のメッセージの「`'<実体のパス>'` で始まる絶対リンク」を空の前置きで出さない）。
- 文書: `docs/guide/routing.md`（英・日）・`running.md`（英・日。再起動で反映する変更の一覧に、読めないディレクトリの下の
  絶対リンクを通るルートを足した）・`examples/config.toml` の「`path` に書いたパスを使う」を直した。`docs/dev/security-and-ops.md`
  に「起動が断るものをリロードが受け付けない」を書いた。実体のパスを検索の権利だけで求めて、こうしたルートも再起動なしで
  絶対リンクをたどれるようにするのは F-371（チケットだけ）。
- 試験: FreeBSD の単体 `open_dir_with_real_path_tests`（たどりの失敗を差し込み、実体のパスが空・その下の絶対リンクは外へ
  出るとして断る・相対リンクはたどる・分かるときは絶対リンクをたどる。本物の `0711` は root なら分かり、root でなければ空。
  `unreadable_if_denied` は `EACCES` だけを変える）。security-e2e の低いポートの段（`www` へ降格した capability mode。root には
  権限が効かない）: `0711` の下の 1 つのファイルのルートとディレクトリのルートを足すリロードが通り、ディレクトリのルートの
  相対リンクは 200・絶対リンクは 404、名前が絶対リンクの 1 つのファイルのルートを足すリロードは `can be searched but not
  read` で断られて前の設定のまま、同じ設定で再起動すると、実体のパスで書いた絶対リンク（1 つのファイルのルートの名前と、
  ディレクトリのルートの中）も 200。メッセージの単体は `s5_capability_mode_leaves_message_tests`（どの OS でも回す）。

### S6-2: 外へ出るルートの断りが、確かめたディレクトリを名指さない

- 事象: `capability_mode_leaves_reason` は「起動時に開いた静的配信のディレクトリの外へ出る」と言ったが、確かめるのは
  `path` を含む最も深い 1 つの起動時のディレクトリの下だけで、先が別の起動時のディレクトリの中でも断る（起動時のルート
  `/var/www` と `/srv/files/robots.txt`、リロードで足す `/var/www/files` → `/srv/files`）。
- 修正: 確かめたディレクトリを名指す（`capsicum::startup_root_containing`。`with_resolved_root` と同じ選び方）:
  `file route path '…' leads outside '<dir>', the static directory opened at startup that contains it: a reload in
  capability mode resolves the route only beneath that directory and follows only links that stay inside it`。
  `running.md`（英・日）・`routing.md`（英・日）・`examples/config.toml` も同じ言い方にした。security-e2e の single-file の
  (iv) の後の SIGHUP は、FreeBSD ではこの文言を待つ。

### S6-3: 本体キャッシュの単体試験が並列の試験に割り込まれる

- 事象: 5 回目の NetBSD のゲストの `cargo test --lib`（全部を並列。負荷の高いホストで 469 秒）で
  `cache::static_file::tests::both_cache_hit_calls_offload_zero_times` が 1 度、2 回目の offload が 1 回（0 回のはず）で落ちた。
- 原因（読んで確かめた）: 本体キャッシュ（`content_cache` の `CONTENT_CACHE`）はプロセスに 1 つで、
  `content_cache::tests::public_api_smoke_test` がその全体を `clear()` で空にする。smoke は `#[serial_test::serial]` だが、
  静的配信の試験は `#[serial]` でないので並列に走る。試験の 1 回目（両方のキャッシュへ入れる）と 2 回目の間に空にされると、
  2 回目は open_file_cache に当たって本体だけ外れ、開き直して読む（Linux 以外は offload 1 回）。ほかの候補は当たらない:
  キーはハンドルの id ごとで、id の掃除（`after_store`・`sweep_ids`）は退いたハンドル・落ちたハンドルの id だけ、
  open_file_cache を空にする呼び出しは試験にも無い、件数の上限は 1024（試験全体で入るのはずっと少ない）、有効期間は 60 秒。
  Linux はキャッシュに無くてもワーカーの上で開いて読む（F-304）ので、offload の回数は外れても 0 のままで、この試験は Linux では
  外れを見られなかった。製品のコードの欠陥ではない（`clear()` を呼ぶのは試験だけ）。
- 修正（試験だけ）: `both_cache_hit_calls_offload_zero_times` と、外側のハンドルで入れた本体が残っていることを確かめる
  `entries_opened_through_an_outer_handle_are_not_seen_by_an_inner_handle` を smoke と同じ既定グループの `#[serial]` にした。
  `both_cache_hit_calls_offload_zero_times` は 1 回目の後にディスクの中身を書き換え、2 回目がキャッシュの中身を返すことも
  確かめる（Linux でも外れが見える）。smoke の最後の `assert_eq!(len(), 0)` は、`#[serial]` でない試験が並列に入れると
  落ちるので、自分のエントリが消えたことで確かめるようにした。規則は `docs/dev/workflow-and-testing.md` に書いた。

### 6 回目で確かめたこと

- 最終の木（aofish の WSL2。錠は手順ごと）: `cargo fmt --check`（ずれは `loaded.rs` の `is_dir` の腕と S5 の試験、`security.rs`
  の FreeBSD の試験の折り返しで、直した）、clippy（`--all-targets -D warnings`。`full`・`full,epoll`・`--no-default-features`）、
  `cargo doc`（`-D warnings`、`--no-deps --no-default-features --features full,api`）、単体（`cache::`・`static_response::`・
  `config::`・`security::`）`full` 427・`full,epoll` 428、自己完結型 E2E（`static_root_reload_tests::`）`full` 32・`full,epoll`
  32 が通った。
- S6-3 の再現（Linux。一時の試験を足して回し、木には入れていない）: 2 回目が当たる試験を 300 回回すループと、smoke（全体を
  空にする）を 4 秒回すループを並べた。`#[serial]` を外した木では 3 回とも 300 回のうち 219・230・226 回が落ち、2 回目は
  書き換えた中身（`edited payload`）を返し、offload は 0 回だった（Linux では offload の数え方では外れが見えない）。この回の木では
  3 回とも 300/300 が通った（2 回目が当たる試験のループは smoke のループが回っている 0.3〜0.9 秒の間に終わり、両者は錠で
  交互に走った）。
- security-e2e の台本の空回し（Linux。サンドボックスは効かない）: `current-switch` は PASS、single-file（OpenBSD の道）は unveil
  の検査の FAIL だけ（期待どおり。`outside-reload=refused`）、F-178 の段までの FreeBSD の道は 5 回目と同じ。低いポートの段の
  `0711` の段（足した行）は Linux では回せない（`sh -n`・`dash -n` だけ）。FreeBSD のゲストで回す。
- 要求の経路: FreeBSD の `strip_root` が空の前置きを断る 1 つの比較（リンクをたどるときだけ）のほかは変えていない。Linux の
  コードは変わらない（`cfg(target_os = "freebsd")`）。計測はしていない。

## 7 回目（2026-12-14。6 回目の木の見直しの指摘）

6 回目は integ/v0120-wave13f（b03390fa）に入った。見直し（2 人＋懐疑役）は、FreeBSD だけのコードを読んで、空の実体のパスは
capability mode の枝でしか生まれず、何の前置きにもならないこと、たどった全部のリンクの形でリロードが次の起動より緩く
ならないこと、`0711` の下の通常ファイルと相対リンクは受け付けること、`startup_root_containing` が実際に使ったルートを
名指すこと、`#[serial]` の組に行き詰まりが無いことを確かめ、次の 6 つを指摘した（止めるものは無し）。S6-3 の診断は確かめられた。

- S7-1（FreeBSD の単体）: `open_dir_with_real_path_tests` は、root でないときに実体のパスが分からない（空）と待ったが、試験が
  作った `priv` は持ち主に読む権利が残る `0711` で、root でない持ち主でも分かり、落ちる（ゲストは root で回すので root の側
  しか走らず、本物のディレクトリで分からない側を確かめていなかった）。持ち主にも読む権利を残さない `0311` にした（root は
  分かり、root でない持ち主は分からない）。ゲスト（root）では、分からない側は差し込んだたどりの失敗（`failing`・`elsewhere`）と、
  security-e2e の低いポートの段（`www` へ降格した capability mode の `0711`）で確かめる。
- S7-2・S7-5（メッセージ）: `unreadable_if_denied` は fd の経路の `EACCES` を全部 `UnreadableOnTheWay` にするので、読めないのが
  ファイルそのもの（別の利用者の `0600` のファイルを指す絶対リンク）や検索もできないディレクトリでも、ありもしない原因
  （検索だけ許すディレクトリ）と効かない手当て（相対リンクにせよ）を言った。また、そうしたディレクトリの下では、起動時の
  ディレクトリより上へ `..` で出る相対リンクもリンクを読む前に断られてこの断りになり、相対リンクなのに「相対リンクにせよ」と
  言い、`running.md` は絶対リンクに限り、そこでは `leads outside` が出ると書いていた。どの段かは見分けず（小さい方）、文言を
  どれにも当てはまる形にした: `capability mode: file route path '…' goes through a link that a reload in capability mode
  cannot follow, because a directory on the way, or the file itself, cannot be read by this process: below such a directory a
  reload follows only relative links that stay inside it; restart veil to apply this change`。`UnreadableOnTheWay` の表示も同じ
  言い方。`routing.md`・`running.md`（英・日）・`examples/config.toml`・`docs/dev/security-and-ops.md` に、そうしたディレクトリの
  下では `leads outside` の代わりにこれが出ること・ファイルそのものが読めないときも出ることを書いた。security-e2e の台本は
  新しい文言（`cannot be read by this process`）を待ち、上へ出る相対リンクの 1 つのファイルのルートを足すリロードも同じ断りで
  （`leads outside` は増えずに）断られることを確かめる（`relative-out-reload=refused`）。
- S7-3（ログ）: 実体のパスが分からないルートを、`cache::root` の 3 つの info のログ（`opened static root`・2 つの `now refers
  to`）が `""` と出した。`StaticRoot::logged_real_path`（`<real path unknown: a directory on the way cannot be read>`）にした。
- S7-4（S6-3 の続き）: smoke（`public_api_smoke_test`）は、まだプロセスの本体キャッシュを 2 回空にしていた。そのうえ
  `ContentCache::clear` は、シャードを 1 つずつ空にした後に大きさの数へ 0 を書いたので、空にした後のシャードへ並行して入った
  エントリの分が数から消え、後でそれを除く `invalidate`・掃除が引いて u64 の上限近くへ回り、プロセスの全部の挿入を断った
  （`#[serial]` の試験の 1 回目が外れ、6 回目と同じ形で落ちる）。smoke は自分のキーだけを触り、`clear` は自分の写しで確かめる
  （`#[serial]` も外した）。`ContentCache::clear` と圧縮結果の `CompressedCache::clear` は、除いた分だけ数（大きさ・件数）を引く
  （`retain`。`sweep` と同じ形。圧縮結果を一緒に捨てるのは公開の `clear()` の方に移した）。`clear()` を呼ぶ製品のコードは今は
  無いので、要求の経路は変わらない。並行して入れながら `clear` を回し、数が残ったエントリの和に等しく、残りを除くと 0 に
  戻ることを確かめる単体を両方に足した（`clear_keeps_the_byte_count_with_concurrent_inserts`・
  `clear_keeps_the_counts_with_concurrent_inserts`）。規則は `docs/dev/workflow-and-testing.md`。
- S7-6: `open_dir_with_real_path_tests` の doc が、たどれないときは字句のパスと言っていた。実体のパスは分からない（空）で、
  そのルートは絶対リンクをたどらない、に直した。

### 7 回目で確かめたこと

- 最終の木（aofish の WSL2。錠は手順ごと）: `cargo fmt --check`（ずれ無し）、clippy（`--all-targets -D warnings`。`full`・
  `full,epoll`・`--no-default-features`）、`cargo doc`（`-D warnings`、`--no-deps --no-default-features --features full,api`）、
  単体（`cache::`・`static_response::`・`config::`・`security::`）`full` 430・`full,epoll` 431、自己完結型 E2E
  （`static_root_reload_tests::`）`full` 32・`full,epoll` 32 が通った。新しい `clear` の 2 つの単体を `full`・`full,epoll` で
  20 回ずつ（20/20）。
- S7-4 の再現（Linux。一時に `clear` を前の形〈空にした後に 0 を書く〉へ戻し、木には入れていない）: 5 回のうち、本体の
  キャッシュの試験は 3 回（数 17 に対して残ったエントリの和 42 など）、圧縮結果の試験は 5 回とも落ちた。
- security-e2e の台本の空回し（Linux）は 6 回目と同じ（`current-switch` は PASS、single-file・F-178 の段は Linux で期待どおりの
  FAIL だけ）。低いポートの段（足した上へ出る相対リンクの断りを含む）と `open_dir_with_real_path_tests`・メッセージの
  FreeBSD の側は、Linux では回せない（`sh -n`・`dash -n` と読んでの確かめ）。FreeBSD のゲストで回す。
- 要求の経路: 変えていない（`clear()` を呼ぶ製品のコードは無い。ログの言い方はリロード・監視・まだ開いていないルートを
  初めて開くときの 1 回だけ）。計測はしていない。

## 残り

- 並行するリロード（SIGHUP・管理 API・VDS）は直列にしていない（以前から。ルートのハンドルは設定の中にあるので、このチケットの
  範囲では混ざらない）→ B-622。
- Windows は確かめてから名前で開く・リロードで監視を付け直さない → B-623。
- 消して作り直したファイルが前の inode の番号を受け継ぎ、大きさと更新時刻も同じなら同じファイルと見なす（`FileIdent`）→ B-624。
- feature を絞ったビルドでだけコンパイルする試験を、どの CI のジョブもコンパイルしていない → B-625。
- ほかの OS（1 回目の木 7b39bc56。2026-12-13 にゲスト・nightly で）: FreeBSD 14.3 x86_64 はビルド・単体 1481・統合 63・自己完結型
  E2E 130・security-e2e（capsicum）PASS、ゲストの確かめ（capability mode の有無の両方で、リンクの付け替え＋SIGHUP・`watch` の最後の段・
  リロードの監視の付け直し）PASS（B-547 も直った）。clippy は `tree_of` が使われない（FreeBSD）で落ちた → 2 回目で Linux だけに
  した。OpenBSD 7.x x86_64 はビルド・単体 1453（`cache::`・`static_response::` は 151）・統合 63・自己完結型 E2E 129 が通り、security-e2e（pledge・unveil）PASS。release のビルドで `tree_of` の dead_code の警告が出た（2 回目で Linux だけにした）。macOS・Windows の nightly の単体の失敗 2 つは
  2 回目で直した（上）。
- 2 回目の木は Linux（aofish の WSL2）でだけ回した。kqueue の監視（`kq::watch_root`・`reattach`・`replace_content`・`handle`）、
  `RootDir::dup_fd`、FreeBSD の `CAP_EVENT` と起動時の表に入れる 1 つのファイルのルートのディレクトリ、OpenBSD の unveil・macOS の
  Seatbelt の範囲（`static_route_scope`）、NetBSD の chroot の後の `after_reload`、Windows の監視（`watch_root(path, dir, file, gen)`）と
  末尾の `/` は、ほかの OS のビルドと試験（どの unix でも回すようにした自己完結型 E2E と `watcher_follows_a_single_file_root_through_its_directory`）
  で確かめる。S1 の security-e2e の 1 つのファイルのルートの確かめ（OpenBSD の unveil・FreeBSD の capability mode）と、S2 の
  ConfigMap の形の試験の 1 段ずつ開く経路（`open_by_hint`）も、ゲストで確かめる（Linux では security-e2e の台本の 1 つのファイルの
  ルートの段を、サンドボックス無しで空回しして、台本そのものの動きだけを確かめた）。
- 3 回目の木も Linux（aofish の WSL2）でだけ回した。FreeBSD の `O_RESOLVE_BENEATH` の `ENOTCAPABLE` から fd の経路へ回ること
  （capability mode の中と外。capsicum の `open_static_ro`・`stat_static` も）、capability mode の中の裸の名前のリロード、
  1 段ずつ開く OS がリンクで返す errno（FreeBSD の `EMLINK`・NetBSD の `EFTYPE`・macOS の `ENOTDIR`）から fd の経路へ回ること、
  R3-B の設定の誤り（OpenBSD・macOS・FreeBSD でだけ効く。Linux では関数を直接試した）、NetBSD の台本の `trap` は、ほかの OS の
  ビルドと試験（`link_shapes_resolve_beneath_the_root_only` 等はどの unix でも回る）とゲストの security-e2e（single-file の
  (v) と `bare.txt`）で確かめる。FreeBSD のゲスト（2026-12-14、3 回目の木）では、自己完結型 E2E の 1 件（R4-1）と単体試験の
  停止（B-681）のほかは通った。
- B-682: 断られたリロードの `Server`・`Via`・`Alt-Svc` の値が残る（5 回目の S5-4 で分けた。ルートの組み立てで断るもの全部）。
- F-371: 読めず検索だけ許すディレクトリの下にリロードで足したルートの実体のパスを、検索の権利だけで求める（6 回目の S6-1。
  今は再起動まで相対リンクだけをたどる）。
- 圧縮結果のキャッシュの `try_insert` は、大きさと件数の数を地図の錠の外で増減する（7 回目の S7-4 で数を見て見つけた
  → [B-690](B-690-compressed-cache-counters-updated-outside-the-map-lock.md)）。置き換え（同じバリアントがある）を数えた後、入れる前にそのパスが `invalidate`・掃除・
  `clear` で除かれると、除いた側が古い大きさを引き、入れる側も引いて入れないので、数が減りすぎる（回ると、そのプロセスの
  圧縮結果は入らなくなる）。初めてのバリアントを 2 つの要求が同時に入れると、件数と大きさが 1 つ分多くなる（戻らない）。
  圧縮の後の挿入（ミスの経路）なので、直すなら置き換えの戻り値で数を直し、錠の中で増減する。7 回目の単体は初めての名前
  だけを入れて、この形を避けている。
- 5 回目の木も Linux（aofish の WSL2）でだけ回した。FreeBSD の capability mode の外のリロードが表を引かないこと（S5-1。
  自己完結型 E2E `b621_a_reload_after_switching_current_reads_the_new_release`・security-e2e の `current-switch`）、1 回の
  `openat` と字句のパスへの戻り（S5-2。単体 `open_dir_with_real_path_tests`・security-e2e の低いポートの段の `0711`）、
  capability mode の断り（S5-3・S5-4。security-e2e の single-file の (iv) の後の SIGHUP）は FreeBSD のゲストで確かめる
  （FreeBSD のコードは aofish ではコンパイルもしていない。読んで確かめた）。
- 4 回目の木も Linux（aofish の WSL2）でだけ回した。FreeBSD の capability mode の外のリロード（R4-1。
  `b621_a_reload_accepts_links_out_of_a_route_that_startup_accepts`・`b621_single_file_route_whose_link_leaves_its_directory_is_a_config_error`）、
  capability mode の中のルートの選び方と実体のパス（R4-2・R4-3。`inner_root_tests`・security-e2e の F-178 の段 5）・外へ出るリンクの
  メッセージ（security-e2e の single-file の (iv) の後の SIGHUP）、R4-5 の設定の誤り、B-681 の試験は FreeBSD のゲストで、R4-10 は
  macOS の nightly、R4-9 は Windows の nightly の clippy で確かめる（aofish には x86_64 の Linux のターゲットしか無く、FreeBSD の
  コードはコンパイルもしていない。読んで確かめた）。

## 関連

- B-582・B-594・B-595・B-604・B-547（このチケットで直した。B-547 は FreeBSD で 2026-12-13 に確かめた）・B-305・B-321・B-349・B-431・B-432・B-522・B-546・B-583・B-584・F-153・F-178・F-304・B-681（4 回目の FreeBSD のゲストで見つけた、試験の側の停止）・B-682（5 回目の見直しで分けた）・F-371（6 回目の見直しの提案）
