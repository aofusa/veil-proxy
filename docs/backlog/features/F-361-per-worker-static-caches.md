# F-361: 静的配信のキャッシュを、ワーカーごとの表にする（全ワーカー共有の DashMap をやめる）

**状態: 完了（2026-12-20、fix/v0120-static-caches。B-690・B-624 と一緒に。2 回目のレビューの 7 件〈下の「見直し」〉を入れた）**

**優先度: P3**

## 背景

- 静的配信の 4 つのキャッシュ（open_file_cache・静的コンテンツキャッシュ・圧縮結果のキャッシュ・事前圧縮の兄弟の表）は、
  プロセスに 1 つの `DashMap`（シャードごとの `RwLock`）で、キャッシュに当たる要求も読みロックを取って外す（共有の原子的な
  書き込み）。憲章の「状態はワーカーのスレッドローカルで完結させる」から外れている。
- B-621 でキーをルートのハンドルの id と名前にし、掃除（捨てたハンドルの id のエントリを除く）は監視とリロードのスレッドだけが
  行う形にした。ワーカーごとの表にするには、この掃除の形を変える必要がある。

（設計の段階で並べた論点〈掃除・メモリの上限・監視の世代・fd の数・統計〉は、下の「作り」で全部決めた。）

## 作り

**見直し（2 回目のレビュー。2026-12-20）**: 1・2 = 本体のキャッシュの同じ版の入れ直しを、置き換え（長さのずれ・要求ごとの確保と
死んだ数）から、エントリをそのまま使って期限だけを延ばす形にした（「同じ版の入れ直し」）。3 = 事前圧縮の兄弟の表の期限切れを、
今の時刻で作り直して索引にも入れる形にした。4 = ワーカーの索引の上限を、引いた要求のルートの上限からプロセス全体の値にし、上限
0 のルートは索引に入れない（「各キャッシュの追い出し方」）。5 = 索引から外した最後の参照の解放を、ワーカーから FS のプールへ移した
（「手放す」）。6 = HTTP/1.1 の事前圧縮の兄弟の当たりで、兄弟の open_file_cache を引き直さない（「事前圧縮の兄弟」）。7 = ハッシュの
衝突の試験を、キャッシュごとに実際に引く関数で書き、比べを消した変異体で落ちることを確かめた（「確かめ」）。

**3 回目のレビュー（2026-12-21）**: 見直し 4 の索引の上限に合わない 1 回目の試験（`a_replaced_or_removed_body_is_not_used_and_is_released_at_the_idle_point`。
要求の設定の 25 バイトを索引の上限として見ていた。GitHub の ci・nightly の全 OS で落ちた）を、プロセス全体の上限と、死んだ本体を
使わずアイドル点で手放すことを見る形に直した（同じ前提の試験はほかに無かった: 索引の件数・大きさを見る試験を全部確かめた）。
c2-1 = 要求が持っている兄弟の表の参照が索引から外れたら、覚えた兄弟のエントリをその場で手放す（「手放す」）。c2-2 = 上限が
下がった後の削りを、入れるとき 16 件まで + 見回りの点・アイドル点の予算に分けた（「各キャッシュの追い出し方」）。c2-3 = 同じ版で
監視の世代だけが進んだ置き換えの試験を足した。c2-4 = 渡すのを見回りの終わり・アイドル点・4,096 件に限り、兄弟の表のエントリは
その場で落とす（「手放す」）。c2-2 の試験の最初の形（600 件の open_file_cache を開いたまま）は OpenBSD の仮想機械で fd の上限〈既定のソフトの値 128〉に
当たって落ちたので、大きな件数は fd を持たない索引の試験に、引く経路の配線は 30 件の試験に分けた（「確かめ」。製品のコードは同じ）。

### 2 段: 共有の表（ストア）とワーカーの索引

- **共有の表**（キャッシュごとに 1 つ。`DashMap<Arc<[u8]>, Arc<エントリ>>`。キーはルートの id の 8 バイト ‖ 名前で、エントリも
  同じ `Arc<[u8]>` を `key` に持つ）: エントリの実体を持つ。触るのはミスの経路（入れる・並行して読み込んだものを採る）・掃除・
  無効化・統計だけ。上限（件数・大きさ）はプロセス全体の値で、数は表の錠の中で `fetch_add` して前の値を上限と比べ、超えたら戻して
  断る（並行しても超えない。除く側も錠の中で引く。B-690）。エントリは入れた後は変えない（変わるのは表から除いたときに立てる
  `dead: AtomicBool` と、本体のキャッシュの同じ版の入れ直しが延ばす有効期限 `renewed_ns` だけ。下の「同じ版の入れ直し」）。
- **ワーカーの索引**（`src/cache/local.rs`。`thread_local!` の `const` 初期化の `Local` に 4 つの `RefCell<Index>`）: 鍵の u64 →
  詰めた並び（`Vec`。`swap_remove` で除く）の添字の `HashMap`（ハッシャは鍵をそのまま返す `PassThrough`）。中身は共有の表の
  エントリへの、このワーカーの参照 1 つ（`Rc<Hold<Arc<エントリ>>>`。本体のキャッシュと圧縮結果は、エントリの本体を持ち主にして
  このワーカーが作った `Bytes::from_owner` も持つ）。参照は冷たい経路（索引に無くて共有の表から採るとき）で 1 回だけ取り、
  ワーカーが索引から外すときに 1 回だけ落とす。
- **当たりの経路**が触るのは、このスレッドの索引と、エントリの変わらない中身の読み取り（鍵のバイト列の比べ・属性）・`dead` の
  読み取り 1 回（Relaxed）・監視しているルートの世代（ルートごとに 1 つのまま。F-272）だけ。要求ごとの複製はこのスレッドの
  `Rc` と、このワーカーが作った `Bytes` の参照カウント（ほかのコアが触らない）だけで、共有の表の錠・エントリの `Arc`・共有の
  原子変数への書き込みは無い。当たり・外れの数は前と同じスレッドごとの行（`StripedCounter`。F-321）。設定の上限・有効期間の
  原子変数（設定の読み込みでだけ書く）は前と同じく読む。
- **ミスの経路**（索引に無い・使えない）: 共有の表を引き（シャードの読みロック 1 回）、使えれば索引に入れる（`Rc` 1 つの確保と
  `Arc` の加算 1 回）。共有の表にも無ければ開いて読み（前と同じ。ワーカーの上か offload）、共有の表へ入れる（並行して同じ版が
  先に入っていればそれを採る = 読み込みの重複は表で 1 つにまとめる。ワーカーをまたいだ待ち合わせはしない）。
- **データプレーンのワーカーだけ**が索引を作る（`listener_workers::spawn_worker_thread` が `cache::local::enter_worker()` を
  呼ぶ。HTTP/1.1・HTTP/2・HTTP/3 のワーカー）。ほかのスレッド（offload・監視・リロード・試験）は共有の表だけを使い、要求が持つ
  値は共有の表のエントリの `Arc`（前と同じ形）。

### 鍵のハッシュ

- 要求ごとに 1 回だけ求める（`cache::At::hashed()`。foldhash の `FixedState` にスレッドの種。`At` が運び、4 つのキャッシュで
  使い回す）。圧縮結果は元の名前のハッシュに符号化とレベルを、事前圧縮の兄弟の open_file_cache の鍵は兄弟の番号を混ぜる
  （`local::mix`。ハッシュを求め直さない）。
- 種はワーカーのスレッドごと（`enter_worker()` が `RandomState` とスレッドの id から決める）。ほかのスレッドの `At` のハッシュは 0
  （使わない）。
- 索引は u64 だけを持ち、当たったエントリが本当にその名前のものかは、エントリの鍵のバイト列と比べて確かめる
  （`At::matches`。確保しない）。同じ u64 の別の名前は前のものを置き換える（試験 `a_hash_collision_never_returns_the_other_key`）。

### 同じ版の入れ直し（本体のキャッシュ。B-496。見直し 1・2）

- open_file_cache の当たらない要求（ルートで無効・期限切れ）の HTTP/2・HTTP/3 は、要求ごとに本体を読んで本体のキャッシュへ入れる
  （`ContentCache::put`）。`put` は鍵をスタックに組んで共有の表をシャードの読みロックで引き、同じ版（更新時刻のある版で、大きさ・
  更新時刻・どのファイルかが同じ）で監視の世代も今のものなら、エントリを作らずに戻る（鍵の `Arc`・エントリの `Arc`・FreeBSD の
  共有メモリへの写しを作らない。錠は読みだけ）。
- 有効期限が切れていれば、そのエントリの `renewed_ns`（`cached_at` からのナノ秒。`AtomicU64`）に今までの経過を書いて期限を延ばす。
  書くのはこの「期限の切れた後の同じ版の入れ直し」だけで、エントリごとに有効期間に 1 回まで（同時に来た要求が同じ値を書くことは
  ある）。当たりは読むだけ: `usable` が `(now - cached_at) - renewed_ns < 有効期間` を、エントリの `renewed_ns` の Relaxed の
  読み取り 1 回で比べる（当たりの経路に足したのはこの読み取りだけ）。
- 置き換えないので、死んだ数は動かず、ワーカーの索引の参照はそのまま使える。エントリの本体・長さ・大きさの数も変わらない（同じ版で
  読んだ長さが違っても〈`fstat` の後の書き換え。offload の `read_to_end` と正確な読み方の差〉、表の長さと数は前のまま）。
- 錠を取ってから同じ版を見つけたとき（同時に入れた要求。`try_insert`）も同じ（延ばすだけ）。同じ版で監視の世代だけが変わった
  ものは、前の本体と前の長さのまま、新しい世代のエントリに置き換える（数は動かない。世代の変わったエントリはどのワーカーも
  使わないので、置き換えは要る。圧縮結果は捨てない）。
- 1 回目の作り（レビューで見つかった）は、同じ版を「前の本体 + 新しく読んだ長さ」の新しいエントリで置き換えていた: (a) 長さが
  違うと大きさの数がずれる（以後、除くたびに足していない長さを引き、0 を下回ると折り返して、以後どの入れる要求も断る）。
  (b) 要求ごとに `Arc` を作り、前のエントリを殺して `DEATHS` を動かし、全部のワーカーが 1 秒ごとに索引を見回っていた。

### 事前圧縮の兄弟（見直し 3・6）

- 有効期間の切れた表のエントリは、探し直した要求が `cached_at` を今にして作り直す（ほかの兄弟の結果は捨てて探し直す。元の
  ファイルが変わったときと同じ）。入れたエントリは、ワーカーならその場で索引に入れる（次の要求は索引で当たる）。切れた
  `cached_at` を写す形は F-361 より前からあり（有効期間の後は要求ごとに探していた）、1 回目の作りではそれが、初めから切れた
  エントリへの要求ごとの置き換え（`Arc` の確保・書きロック・`dead` と死んだ数）になり、どのワーカーも採らなかった。
- HTTP/1.1 の事前圧縮の兄弟の当たりは、索引を 3 回引いていた（元のファイルの open_file_cache・兄弟の表・兄弟の open_file_cache）。
  ワーカーの表の参照（`TableHold`）が兄弟ごとに兄弟の open_file_cache の `Rc` を覚え（`Cell`。このスレッドだけが読み書きする）、
  除かれていない（`dead`）・使える（有効期限・監視の世代。open_file_cache の当たりと同じ `usable_at`）・元のファイルより古くない・
  表の大きさと更新時刻に合う間は、引き直さずに使う（open_file_cache の当たりとして数える。共有の書き込みは無い）。使えなければ
  前と同じく兄弟の open_file_cache を引き、当たった `Rc` を覚え直す（前に覚えたものは `retire` へ）。覚えたものが共有の表から
  除かれたら、見回り（`Held::dead`）が表の参照ごと索引から外す（覚えた fd を持ち続けない）。表の当たりの確かめは表のエントリの
  `dead` だけ（覚えたものは使うときに確かめる）。

### 手放す（外れたエントリへの参照）

- 共有の表からエントリを除く全部の経路（置き換え・上限・無効化・掃除・空にする）は、表の錠の中で `dead` を立て、錠を出てから
  `local::note_death()`（プロセスに 1 つの死んだ数 `DEATHS` の `fetch_add`。除く側だけが書く）を呼ぶ。
- ワーカーは、(i) その名前を次に引いたとき（`dead`・有効期限・世代を見て外す）、(ii) 1 秒ごとの見回り（引く要求の先頭で、
  このスレッドの時刻を比べ、1 秒たっていれば `DEATHS` を 1 回読む。動いていたときだけ、引く要求ごとに `SCAN_STEP` = 256 件
  ずつ索引を後ろから確かめる）、(iii) アイドル点（`upstream::release_stale_worker_routes` の最後の `cache::local::release_dead()`。
  HTTP/1.1・HTTP/2 のワーカーは受理が 1 秒来なかったとき、HTTP/3 のワーカーは受信が待ちの期限で終わったとき。1 回に
  `IDLE_STEP` = 4,096 件まで。残りは次のアイドル点と、次に引く要求が 1 秒を待たずに続ける）、
  (iv) 索引が上限に達したとき（決まった順で外す）に手放す。スレッドが終わると索引ごと落ちる。
- **解放はワーカーでしない（見直し 5）**: 索引から外した参照（見回り・引いたときの期限切れ・入れるときの上限・置き換え）は
  `Local::retire` に渡す。それが最後の参照なら（`Rc::try_unwrap` → `Arc::into_inner`。ほかのワーカー・要求が同時に手放しても、
  中身を取るのは 1 つだけ）、中身（`FileEntry`・`CachedContent`・`StoredVariant`）をワーカーの `Grave`（種類ごとの `Vec`）へ
  移す。本体のキャッシュと圧縮結果は、先にこのワーカーが作った `Bytes` を落とす（エントリが本体を持っているので解放は起きない）。
  事前圧縮の兄弟の表のエントリ（名前・検証子・鍵の小さい `Arc` の数個）は、渡すより落とす方が安いので、その場で落とす（3 回目の
  レビュー c2-4）。`Grave` は 1 つの閉包で FS のプールへ渡す（`runtime::offload::offload_detached`）。fd を閉じる・本体を返す
  （大きい本体の `munmap`）・FreeBSD の `ShmRegion::drop`（`REGIONS.rcu`）はプールのスレッドで走る。
  - **渡すとき（3 回目のレビュー c2-4）**: 見回りが終わったとき（見回りの途中でなければ、1 秒ごとの見回りの点 = `tick`）・
    アイドル点・移したものが `GRAVE_FLUSH` = 4,096 件に達したときだけ。2 回目の作りは見回りの 1 歩ごとに渡していたので、見回りの
    間は続く要求（当たりを含む）が 1 つずつ渡していた。**ワーカーが N 件の最後の参照を外す見回り（purge・clear・掃除の後）が
    渡すのは ⌊N / 4,096⌋ + 1 回まで**（2 回目の作りは見回りの歩数 = 索引の件数 / 256 回）。引いたときの期限切れ・置き換え・
    入れるときの上限が外した数件は、次の 1 秒ごとの見回りの点か、アイドル点か、4,096 件で渡す。
  - **渡す 1 回の費用**: 閉包の `Box` 1 つ・プロセスに 1 つの数 `DETACHED_JOBS` の `fetch_add`（全ワーカーが書く原子変数）・
    プールの列の `Mutex` への push・`Condvar::notify_one`（Linux の std の futex の `Condvar` は、待っているプールのスレッドが
    あってもなくても `futex_wake` を 1 回呼ぶ。2 回目の票の「待っているスレッドがあれば」は誤り）。ブロックしない。
  - **1 回の要求の引きが払うもの**: 上限まで削る（下の「各キャッシュの追い出し方」）と見回りを合わせて `SCAN_STEP` = 256 件、
    入れるときに外す `EVICT_STEP` = 16 件、外したものの `Vec` への移し替え（解放しない）、渡す 0 回か 1 回。アイドル点は
    `IDLE_STEP` = 4,096 件と渡す 1 回。
  - **外した fd・本体が残る長さ**: そのワーカーの見回りが終わるまで（索引の件数 / 256 回の引き）か、次の 1 秒ごとの見回りの点か、
    アイドル点まで（+ プールの列の待ち）。溜まるのは 4,096 件まで。静的配信をしなくなりアイドルにもならないワーカーは、移した
    ものも持ち続ける（索引の死んだ参照と同じ上限。下の文書の記述）。
  - **要求が持っている表の参照が索引から外れたとき（3 回目のレビュー c2-1）**: 兄弟の表の参照（`TableHold`）は兄弟の
    open_file_cache のエントリを覚えるので、応答（HTTP/1.1 の兄弟の `sendfile` は送り終えるまで表の参照を持つ）が持っている間に
    索引から外れると、2 回目の作りでは、ほかの兄弟の覚えた fd を応答の終わりまで持ち、最後の参照ならワーカーで閉じていた。今は
    `Rc::try_unwrap` が失敗したとき（応答が持っている）も、覚えたものを取り出して `retire` へ渡し（最後の参照なら `Grave` へ）、
    その参照に「外れた」と印を付けて、以後は覚えない。応答が使っている兄弟のエントリは応答が自分の参照を持つので、取り出しても
    使えなくならない。
  - fd は増えない（移すのは同じ `FileEntry`。1 ファイルの 1 つの版に fd は 1 つのまま）。停止のときは、プールへ渡したものを
    `detached_jobs()` が待つ。スレッドの終わりに残った `Grave` は、そのスレッドで落ちる。
  - 残る形（見直し前と同じ）: 要求が持っている間に外れたエントリ（要求の `Rc` の複製が最後の参照）は、その要求が終わったときに
    そのワーカーで解放される（引きの中ではなく要求の終わり）。共有の表の側で除いたとき（ミスの経路の置き換え・上限で 1 割を除く・
    無効化・掃除）にどのワーカーも持っていないエントリは、除いたスレッドで解放される。
- 受理のループ・HTTP/3 のループに数えるものは足していない。監視の世代はルートごとに 1 つのまま（ワーカーへ写さない）。
- **手放すまでの上限（文書の記述）**: 外れたエントリのメモリと（open_file_cache の）fd は、使ったワーカーがそれぞれ手放すまで残る。
  静的配信の要求を受けているワーカーは見回りで 1 秒ほど（+ 索引の件数 / 256 回の引き）の中に、アイドルになったワーカーは
  アイドル点（索引の件数 / 4,096 回）で手放す。**静的配信をしなくなり、アイドルにもならない（新しい接続・パケットを受け続ける）
  ワーカーは、採ったものを持ち続ける
  （最大で各キャッシュの上限）。** したがって最悪の上限超えは「共有の表の上限 + そのようなワーカーごとに上限まで（死んだエントリ）」
  （open_file_cache の fd も同じ: `max_entries` + ワーカーごとに `max_entries`）。ガイド（`compression-cache.md`・`configuration.md`
  英日）と `examples/config.toml` に書いた。

### 各キャッシュの追い出し方（どれもヒットで新しさを書かない）

| キャッシュ | 共有の表が満ちたとき | そのほか | ワーカーの索引の上限（プロセス全体の値。見直し 4） |
|---|---|---|---|
| open_file_cache | 錠を出て、作った時刻（`cached_at`）の古い順に `max(上限 / 10, 超えた数 + 1)` 件を除き、1 回だけやり直す（それでも空かなければ入れない。B-495） | 有効期限（`valid_duration_secs`）・監視の世代・版の違いで外す | 件数 = `open_file_cache_max_entries` |
| 静的コンテンツキャッシュ | 入れない（件数・大きさのどちらか） | 有効期限・世代・版（B-349）。同じキーの置き換えは大きさの差だけを予約 | 件数・大きさ = `[static_file_cache]` と全 File ルートの `[route.static_file_cache]` の上限の大きい方（大きさは参照する本体の和） |
| 圧縮結果のキャッシュ | 入れない（本体のキャッシュと同じ上限） | 有効期限・世代・元のファイルの同一性（`FileIdent`） | 本体のキャッシュと同じ値 |
| 事前圧縮の兄弟の表 | 錠を出て、順序を問わず約 1 割（`max(上限 / 10, 1)` 件。`DashMap` の走査の先頭から）を除き、1 回だけやり直す | open_file_cache と同じ有効期限・世代・元のファイルの同一性。有効期限の切れたエントリは、探し直した結果で `cached_at` を今にして作り直す（ほかの兄弟は探し直す。見直し 3） | 件数 = `open_file_cache_max_entries`（表の上限も、ルートの値とこれの小さい方にした） |

ワーカーの索引は上限に達すると、決まった位置（巡回する添字）から外す。外したものが生きていれば共有の表に残るので、次に引けば
冷たい経路で採り直す。

- **索引の上限はルートに依らない（見直し 4）**: 索引はルートに共通なので、引いた要求のルートの上限で外すと、上限の小さいルートの
  1 回の要求がほかのルートの参照を何千件も外し（O(n) の停止と共有の `Arc` の減算、続いて採り直し）、上限 0 のルート（「何も
  キャッシュしない」）の要求は索引を毎回空にしていた。上限は共有の表がそのキャッシュで持ち得る最大の数にする: open_file_cache は
  ルートの上限が `open_file_cache_max_entries` との小さい方なので、その値（兄弟の表も同じ規則にそろえた）。本体のキャッシュは
  ルートの上限がグローバルより大きくできるので、設定の読み込み（`apply_global_cache_settings`。起動とリロード。B-185 の順で、
  リロードが通ってから書く）で、`[static_file_cache]` と全 File ルートの `[route.static_file_cache]` の `max_entries`・
  `max_total_bytes` の大きい方を求めて原子変数に置く（`content_cache::configure_static_index_bounds`。圧縮結果も同じ値）。
  索引がこれより小さいと、上限の大きいルートの共有の表のエントリを索引が外し続け、これより大きくしても持つものは増えない。
- 要求のルートの上限が 0 なら、共有の表のエントリを貸すだけで索引に入れない（ほかのルートの参照も外さない）。
- **上限が下がったとき（3 回目のレビュー c2-2）**: 入れるときに外すのは `EVICT_STEP` = 16 件まで（ふだん要るのは 1 件。大きい本体を
  入れるときに小さいものを数件）。索引は覚えた上限（入れたときの値）を超えたまましばらく残り、続く引きの見回りの点
  （`tick`。見回りと合わせて `SCAN_STEP` = 256 件）とアイドル点（`IDLE_STEP` = 4,096 件）が上限まで削る。2 回目の作りは、
  リロードで上限が下がった後に最初に入れる要求が、超えた分を全部（前の上限 − 新しい上限。数万件の `HashMap` の除去・外したものの
  `Vec` の伸長・共有の `Arc` の減算）その要求の中で外していた。1 回の引きが索引に対してする仕事は `SCAN_STEP` + `EVICT_STEP` 件まで。

### fd を持つもの（open_file_cache の fd は 1 ファイルに 1 つのまま）

| 使い方 | 使う間の fd の持ち主 |
|---|---|
| 共有の表 | `Arc<FileEntry>` の `shared_file: Arc<std::fs::File>`（エントリに 1 つ） |
| ワーカーの索引 | `LocalFile(Rc<Hold<FileEntry>>)`（`Hold` が表のエントリの `Arc` を 1 つ持つ） |
| HTTP/1.1 の静的配信（`sendfile`・kTLS のゼロコピー・ユーザー空間の TLS の読み取り・FreeBSD の `sf_hdtr`） | `runtime::io::File` の新しい形 `FileInner::Local(Rc<dyn LocalFd>)` = ワーカーの索引の `Rc` の複製（要求の間。複製・破棄はこのスレッドの参照カウントだけ） |
| ページキャッシュに無い範囲の読み取り（`read_at` → offload。Linux） | `LocalFd::shared()` が返す `Arc<std::fs::File>` を offload の閉包へ移す（別のスレッドへ渡すのはこの `Arc` だけ） |
| 索引を持たないスレッド・表に入れなかったエントリ | `runtime::io::File::from_shared(Arc<std::fs::File>)`（前と同じ） |
| 期限の切れたエントリを開き直すとき（B-348 の fd の引き継ぎ） | `ReusableFileInfo` の `Arc<std::fs::File>`（offload の閉包へ移す。前と同じ） |
| HTTP/2・HTTP/3 の静的配信 | 当たりでは fd を使わない（本体のキャッシュ）。ミスは開いた fd で読み、その fd を open_file_cache のエントリへ入れる（前と同じ） |
| 事前圧縮の兄弟 | 兄弟自身の open_file_cache のエントリ（鍵は元のファイルのハッシュに兄弟の番号を混ぜた値）。ワーカーの表の参照（`TableHold`）は兄弟ごとに、そのワーカーの open_file_cache の索引と同じ `Rc` の複製を覚える（fd は増えない。見直し 6） |

fd を使うのは、持ち主を持つ間のオフセットを明示した同期の読み取り（`pread`・`preadv2(RWF_NOWAIT)`・`sendfile`）だけで、io_uring には
渡さない。試験 `an_io_file_from_a_cached_handle_keeps_the_fd_until_it_is_dropped`（両バックエンド）: 索引のエントリから作った
`runtime::io::File` は、無効化 → 共有の表の掃除 → ワーカーの見回りの後も fd を持ち（`fstat` の装置と inode が一致し、`read_at` が
読める）、落とすと fd が閉じる。offload へ渡す `Arc` の複製も同じ。

### スレッドの境をまたぐもの

1. 共有の表のエントリ（`Arc<FileEntry>`・`Arc<CachedContent>`・`Arc<StoredVariant>`・兄弟の表の `Arc<Entry>`）: 全スレッドが
   共有する（中身は変わらず、`dead` は `AtomicBool`。`Send + Sync`）。ワーカーはそれを `Rc<Hold<_>>` で包み、`Rc` はスレッドを出ない
   （`CachedFileInfo` の `Local` は `!Send`。要求の Future の中だけで使う）。
2. ワーカー → offload: `LocalFd::shared()` の `Arc<std::fs::File>`、`At::owned()` の（`Arc<StaticRoot>`, `String`）、
   `ReusableFileInfo`（`Arc` だけ）。offload → ワーカー: 開いて作った `FileEntry`・本体（所有する値）。
3. 除く側（どのワーカーのミスの経路・監視・リロード・試験）→ ワーカー: エントリの `dead`（表の錠の中で Relaxed で立てる）と
   `DEATHS`（錠を出てから Release で足す。ワーカーは見回りで Acquire で読み、その後の `dead` の読み取りは足す前に立てた印を見る）。
4. 本体の `Bytes`: ワーカーが `Bytes::from_owner(共有のエントリの本体の複製)` で作り、要求ごとの複製はそのワーカーの中だけ。
   FreeBSD の共有メモリの本体（`cache::shm`。h2c の `sendfile`）は本体のアドレスで探すので、`from_owner` で包んでも同じ場所を指す
   （`cache::shm` はプロセス共有のまま）。
5. スレッドの終わり: `thread_local` の `Local` が落ちると索引の参照が全部落ちる（試験 `a_worker_thread_releases_its_references_when_it_exits`・
   `a_worker_thread_releases_its_bodies_when_it_exits` が、スレッドの終わりの後に共有の表のエントリの参照カウントが戻ることを見る）。
6. 種: ワーカーごとに `enter_worker()` が決める（ほかのスレッドへ渡さない）。
7. 解放（見直し 5）: ワーカーの `Grave` の中身（`FileEntry`・`CachedContent`・`StoredVariant`。どれも共有の表に
   入っていた `Send + Sync` の値で、ワーカーの `Rc` は含まない）を 1 つの閉包へ移して FS のプールへ渡す。

### `RefCell` の借用

- 索引の借用は、`.await`・キャッシュのほかの関数の呼び出し・エントリの破棄（fd を閉じる・最後の参照を落とす = 任意の `Drop`）を
  またがない。除いた・置き換えたものは借用の区画を出てから手放す（`Local::retire`。`step()`・`adopt()`・`lookup()` の形）。
  `Grave` の借用は移し替えの間だけで、その中で落とすのはこのワーカーの `Rc` と、このワーカーが作った `Bytes`（どちらも最後の
  参照ではない）だけ。兄弟の表の参照が覚えた兄弟の `Rc` は `Cell` の取り出しと戻しで読む（借用を持たない）。
- 試験 `lookup_sweep_and_insert_on_one_thread_do_not_overlap_borrows`: 1 つのスレッドで引く → 見回り → 入れる（共有の表の置き換えで
  前のエントリが死に、見回りの最中に索引から落ちる）を続けても借用が重ならない。

### `cfg` の門（触ったもの）

| 門 | 何 |
|---|---|
| `feature = "cache"` | `cache::local`（モジュール全体）、`At::h`・`with_hash`・`key_hash`・`matches`・`shared_key`、事前圧縮の兄弟の `Source::Local`・`Shared`、`listener_workers` の `enter_worker()`、`upstream` の `release_dead()`、圧縮結果の再公開 |
| `not(feature = "cache")` | `At::hashed` は何もしない、事前圧縮の兄弟の `Source`（無効版）、`cache` の無いビルドの `CachedFileInfo::io_file`（共有の fd） |
| `unix` / `windows` / `not(any(unix, windows))` | `FileId::of`（B-624: unix は ctime の秒とナノ秒、Windows は作成時刻、ほかは前と同じ） |
| `target_os = "linux"` | `FileId::from_statx`（ctime を足した）・`statx` の mask（`STATX_CTIME`）、`File::read_offloaded`（`Local` の fd を `LocalFd::shared()` で渡す） |
| 門無し | `runtime::io::File` の `FileInner::Local` と `LocalFd`（全 OS・全 feature。`cache` の無いビルドは作らない） |
| 試験 `unix` | fd の持ち主の試験、B-624 の試験 |

コンパイルを確かめたのは Linux の `full`・`full,epoll`・`--no-default-features`・`full,api`（clippy `--all-targets -D warnings`）と
rustdoc（`full,api`）。Windows・macOS・BSD はこの作業の機械では確かめていない（足した OS ごとの値は std の `MetadataExt` の
`ctime`・`ctime_nsec`〈全 unix〉と `creation_time`〈Windows〉だけ）。main へ入れる前に `ci.yml` と nightly（Windows・macOS の単体と
clippy）を枝で回す。

### システムコール

要求の経路のシステムコールは変えていない（当たりは前と同じく 0。ミスで開く・読む経路は同じ関数）。B-624 の変更時刻は同じ `fstat`・
`statx` の結果から取る（`statx` の mask に `STATX_CTIME` を足しただけ）。見直し 5 で、外したものをプールへ渡すときに、プールの
`Condvar::notify_one`（Linux の std は待っているスレッドの有無にかかわらず `futex_wake` を 1 回。offload がすでに使っているもの）
がワーカーに増え（見回り 1 回につき 1 回まで。上の「渡すとき」）、close(2)・munmap はワーカーからプールへ移った。seccomp の
許可の一覧に足したものは無い。

## 確かめ

### 単体試験（両バックエンド。新しい試験は 20 回続けて）

- open_file_cache: `a_worker_hits_its_own_index_and_another_worker_adopts_the_stored_entry`・
  `an_entry_evicted_by_another_worker_is_not_used_and_is_released_at_the_idle_point`・
  `purge_and_retired_roots_release_worker_references_at_the_idle_point`・`a_watch_generation_change_is_a_miss_in_every_worker`・
  `the_entry_limit_holds_when_threads_insert_at_the_limit_together`・`lookup_sweep_and_insert_on_one_thread_do_not_overlap_borrows`・
  `a_worker_thread_releases_its_references_when_it_exits`・`an_io_file_from_a_cached_handle_keeps_the_fd_until_it_is_dropped`
- 静的コンテンツキャッシュ: `a_worker_hits_its_own_body_and_another_worker_adopts_the_stored_body`・
  `a_replaced_or_removed_body_is_not_used_and_is_released_at_the_idle_point`・`a_watch_generation_change_is_a_miss_in_every_worker`・
  `limits_hold_exactly_when_threads_insert_at_the_limit_together`（件数の上限 16 と大きさの上限 160 のそれぞれで、ちょうど
  (16 件, 160 バイト) に止まる）・`a_worker_thread_releases_its_bodies_when_it_exits`
- 圧縮結果: `a_worker_hits_its_own_variant_and_another_worker_adopts_it`・
  `a_replaced_or_removed_variant_is_not_used_and_is_released_at_the_idle_point`・`limits_hold_exactly_when_threads_insert_at_the_limit_together`・
  B-690 の 3 件
- 事前圧縮の兄弟の表: `workers_adopt_the_table_entry_and_release_it_at_the_idle_point`・
  `the_table_limit_holds_when_threads_insert_at_the_limit_together`
- 索引: `a_hash_collision_never_returns_the_other_key`・`sweep_removes_only_dead_entries_and_keeps_the_rest_reachable`・
  `make_room_keeps_the_count_and_the_size_under_the_caps`・`tick_scans_only_after_a_death`・
  `the_idle_point_scans_a_bounded_number_and_the_next_lookup_continues`
- B-624: `a_file_recreated_with_the_same_inode_size_and_mtime_is_another_file`
- 見直し（2 回目のレビュー）で足したもの。どれも実際に引く関数（`get_or_fetch_in`・`peek_in`・`get_cached_in`・`put`・
  `try_insert`・`hit`・`lookup_in`）を通す:
  - 1（同じ版の入れ直しの長さ）: `a_same_version_refresh_with_another_read_length_keeps_the_byte_count`（長さ 100 → 90 の `put`、
    錠の中の経路 `try_insert` で 80 と 120。毎回、大きさの数 = 表の長さの和。除いた後は (0 件, 0, 0 バイト)）
  - 2（要求ごとの入れ直し）: `re_putting_an_unchanged_file_builds_nothing_and_kills_nothing`（1,000 回の `put` で、エントリは同じ
    `Arc`・このスレッドの `note_death` の数〈試験用のスレッドごとの数。`DEATHS` はほかの試験も動かす〉が 0・エントリを作る経路
    〈鍵とエントリの確保〉の数が 0。有効期間〈1 秒〉の後も、延ばすだけで同じ `Arc`・0・0 のまま、ワーカーがまた当たる）
  - 3（兄弟の表の期限）: `an_expired_table_entry_is_renewed_and_the_next_request_is_an_index_hit`（期限の後の 1 回目で作り直し、
    続く 3 回は索引で当たり、表のエントリは同じ `Arc`、死んだ数 0）
  - 4（ルートに依らない上限）: `a_route_with_a_small_or_zero_limit_does_not_evict_another_routes_handles`（open_file_cache）・
    `..._bodies`（本体）・`..._variants`（圧縮結果）・`..._tables`（兄弟の表）。上限の大きいルートで 50 件を索引に入れた後、
    上限 2 のルートの要求が 51 件目を入れても 51 件のまま、上限 0 のルートの要求は当たりを返すが索引は 51 件のまま
  - 5（解放）: `a_sweep_hands_the_last_references_to_the_pool`（見回りが外した 5 件はこのスレッドで落ちず、渡すのを止めている間は
    持ち続け、渡すと 1 つのプールのスレッドで 5 件とも落ちる）・`a_released_body_is_freed_off_the_worker_thread`（除いた本体の
    最後の参照が、要求の引きの見回りとアイドル点のそれぞれで外れたとき、本体の持ち主が落ちるのはワーカーのスレッドでない。
    FreeBSD は本体を共有メモリへ写すので除く）
  - 6（兄弟の参照）: `a_worker_reuses_the_remembered_sibling_handle`（ワーカーのスレッドで、3 回目からは open_file_cache の索引を
    引く数が 0。兄弟の open_file_cache のエントリを除くと、引き直して〈1 回以上〉覚え直し、次はまた 0）
  - 7（ハッシュの衝突）: `two_names_on_one_index_hash_never_return_each_other`（open_file_cache。`peek_in` と `get_or_fetch_in`）・
    `two_names_on_one_index_hash_never_return_each_others_body`（本体）・`two_keys_on_one_index_hash_never_return_each_others_variant`
    （圧縮結果。名前の違う 2 つと、1 つの名前の (gzip, 6)・(gzip, 1)・(br, 5) を試験用の印で同じ位置に置く）・
    `two_originals_on_one_index_hash_never_return_each_others_siblings`（兄弟の表。同じファイルへのハードリンク 2 つ = 元のファイルの
    同一性も同じ）。2 つの鍵を `At::with_hash` で索引の同じ位置（42）に置き、もう一方の鍵のエントリを返さないことを見る
  - 見直しで変えた試験: `lookup_sweep_and_insert_on_one_thread_do_not_overlap_borrows`（索引の上限がルートの上限 8 でなくなったので、
    見回りの後に索引 ≤ 表の件数 ≤ 8 を見る）・`workers_adopt_the_table_entry_and_release_it_at_the_idle_point`（1 回目で索引にも
    入れるので、1 回目の後の参照の数が 2 → 3）
- 3 回目のレビューで足した・直したもの:
  - c2-1: `a_table_handle_held_by_a_response_lets_go_of_the_other_siblings_when_it_leaves_the_index`（ワーカーのスレッドで、表の参照が
    br と gz の兄弟を覚え、br の応答が表の参照を持ったまま gz の open_file_cache のエントリを除く。アイドル点の見回りの後、表の
    参照は覚えたものを持たず〈0 件〉、gz のエントリの最後の参照は `Arc` から出て渡す側へ移り〈`Weak` が戻らない・移したものが
    1 件〉、外れた参照に覚えさせても 0 件のまま）
  - c2-2: `make_room_evicts_a_bounded_number_and_trim_reaches_the_lowered_bound`（索引だけ。件数の上限 1,000 → 10 で 1 回に 16 件、
    削るのは予算どおり、大きさの上限も）・`a_lowered_bound_is_trimmed_within_the_lookup_and_idle_budgets`（ワーカーの索引〈fd を持たない
    圧縮結果の参照〉868 件で上限を 10 に下げる: 入れるときに 16 件、引く要求の見回りの点ごとに 256 件まで、4 回で 10 件。もう 1 回は
    アイドル点の 1 回で 10 件）・`a_lowered_bound_evicts_a_bounded_number_on_insert_and_the_next_lookup_trims_the_rest`（実際に引く
    経路。open_file_cache の 30 件の索引で上限を 10 に下げ、入れる要求の後は 30 + 1 − 16 = 15 件、次の引きで 10 件以下）。
    3 回目の最初の形は 600 件の open_file_cache を開いたままにし、OpenBSD の仮想機械〈既定のソフトの上限 128〉で開くのが `EMFILE` に
    なった（製品の誤りではない）。大きな件数は fd を持たない索引で、引く経路の配線は 30 件で見る形に分けた（docs/dev の規則）
  - c2-3: `a_watched_same_version_refresh_after_a_generation_bump_keeps_the_byte_count`（監視の世代を進めてから同じ版を 90 バイトで
    入れ直す: 置き換わり〈死んだ数 1〉、本体と長さは前の 100 バイト、数 = 表の長さの和、当たりは前の本体、除けば (0, 0, 0)）
  - c2-4: `a_purge_hands_its_releases_to_the_pool_once_per_scan_not_once_per_step`（600 件の本体を引いたワーカーで表を空にし、
    見回りの間の引き〈3 回〉では渡さず〈移したものは溜まる〉、見回りの終わりに 1 回だけ渡す）
  - 直した 1 回目の試験: `a_replaced_or_removed_body_is_not_used_and_is_released_at_the_idle_point`（索引の上限を要求の設定の 25 バイト
    として見ていた。今は、死んだ b を持ったまま (3 件, 30 バイト) でプロセス全体の上限の中、アイドル点で b を手放して (2, 20)、
    b は引いても使わない）

（結果の数は下の「検査」の表。）

### 見回りの時間（`cache::local::tests::scan_time`、`cargo test --release --lib --features full -- --ignored scan_time`、aofish）

1 つの索引に N 件（エントリは別々の確保の上にあり、間に大きさの違うごみの確保を挟む。生きているものだけ = 見回りが除くものは
無い最悪の読み取り）を入れ、索引の全部・1 回の引きの分（`SCAN_STEP` = 256 件）・1 回のアイドル点の分（`IDLE_STEP` = 4,096 件）を
見回る時間の中央値（7 回）。冷 = 毎回 128 MB を書いてキャッシュを追い出してから、暖 = 続けて。

| 件数 | 全部 冷 | 全部 暖 | 1 回の引き（256 件）冷 | 暖 | 1 回のアイドル点（4,096 件）冷 | 暖 |
|---|---|---|---|---|---|---|
| 1,024（`[static_file_cache]` の既定の上限） | 18.1 µs | 0.91 µs | 6.7 µs | 0.21 µs | 17.6 µs | 0.90 µs |
| 10,000（`open_file_cache_max_entries` の既定） | 133.9 µs | 16.2 µs | 6.7 µs | 0.17 µs | 53.6 µs | 2.9 µs |
| 100,000 | 1,172.9 µs | 986.6 µs | 6.7 µs | 0.15 µs | 55.8 µs | 3.8 µs |

（もう 1 回〈アイドル点の列の無い 1 つ前の版〉: 全部の冷 12.5 µs・103.7 µs・982.6 µs、256 件の冷 4.8〜5.4 µs。）
1 回の引きに足すのは冷えていても 7 µs ほどまで、アイドル点は 56 µs ほどまで（全部を 1 度に見ると 10 万件で 1.2 ms）。見回りは
`DEATHS` が動いたときだけ走る（ふだんは 1 秒に 1 回の原子的な読み 1 回）。

### 計測（aofish、dist〈fat LTO・codegen-units 1・シンボル残し〉、A/B と同じ計測の中の A/A、両バックエンド）

配置: `tools/perf/proxy_ab.py`、veil のワーカー 8（CPU 0-7）、負荷は CPU 8-13（6 スレッド）、128 接続（HTTP/2・HTTP/3 は 10 本の
ストリーム）、5 秒 × 5 周（base と new を周ごとに入れ替える）。base = main 267c8358、new = この変更。A/A = new と、new の
バイナリの複製。命令数・サイクル数はユーザー空間の 1 要求あたり（`perf stat` の中央値）。

#### 静的配信（`--cases _file_`）、io_uring

| ケース | 命令/要求 base | new | A/B 比 | A/A 比 | サイクル/要求 A/B 比 | A/A 比 | rps A/B 比（new の勝ち） | A/A 比（勝ち） |
|---|---|---|---|---|---|---|---|---|
| h1_file_3b | 11,802 | 11,683 | 0.990 | 1.000 | 0.917 | 1.031 | 0.949（1/5） | 0.967（0/5） |
| h1tls_file_3b | 14,927 | 14,802 | 0.992 | 1.000 | 0.944 | 0.984 | 1.013（2/5） | 0.973（1/5） |
| h2c_file_3b | 16,904 | 16,730 | 0.990 | 1.000 | 0.841 | 0.965 | 1.148（5/5） | 1.043（4/5） |
| h2_file_3b | 17,254 | 17,082 | 0.990 | 1.000 | 0.794 | 0.984 | 1.192（5/5） | 0.994（2/5） |
| h3_file_3b | 30,920 | 30,768 | 0.995 | 1.000 | 0.892 | 0.962 | 1.092（4/5） | 1.042（3/5） |
| h1_file_54k | 12,311 | 12,164 | 0.988 | 1.000 | 0.975 | 0.993 | 0.989（1/5） | 1.006（3/5） |
| h1tls_file_54k | 52,131 | 51,957 | 0.997 | 1.000 | 0.953 | 0.974 | 1.070（5/5） | 1.007（4/5） |
| h2c_file_54k | 16,947 | 16,764 | 0.989 | 1.000 | 0.954 | 1.032 | 1.079（3/5） | 0.990（2/5） |
| h2_file_54k | 50,400 | 50,217 | 0.996 | 1.000 | 1.003 | 0.982 | 0.995（3/5） | 0.998（2/5） |
| h3_file_54k | 278,635 | 278,568 | 1.000 | 1.000 | 0.975 | 0.985 | 1.004（3/5） | 1.002（4/5） |

命令数は A/A が ±0.05% の中で、A/B は全部のケースで減る（−0.0〜−1.2%。当たりの経路が共有の表の読みロックの取得・解放と
エントリの `Arc` の複製・破棄をしなくなった分）。サイクル数は HTTP/2 の小さいファイルで −16〜−21%（A/A は −2〜−4%）、
rps は h2c・h2 の 3 バイトで +15〜+19%（5/5 勝ち。A/A は +4%・−1%）。h1_file_3b の rps の −5%（1/5）は A/A でも −3%（0/5。同じバイナリ）で、
このケースの揺れの中（周ごとの値が 27 万〜79 万と揺れる。命令数は −1%、サイクル数は A/B −8%）。

#### 圧縮するルート・事前圧縮した兄弟のあるルート（`--compressed --precompressed`、gzip を受け付ける要求）と h1_proxy_3b、io_uring

`*_zfile_54k` は 54 KB のテキストを gzip（レベル 1）で圧縮して返すルート（open_file_cache・本体・圧縮結果の 3 つのキャッシュに
当たる）、`*_pcfile_54k` は `index.html.gz` を置いたルート（open_file_cache・兄弟の表・兄弟の open_file_cache に当たる。HTTP/1.1 は
兄弟を `sendfile`、HTTP/2・HTTP/3 は兄弟の本体のキャッシュ）。

| ケース | 命令/要求 base | new | A/B 比 | A/A 比 | サイクル/要求 A/B 比 | A/A 比 | rps A/B 比（new の勝ち） | A/A 比（勝ち） |
|---|---|---|---|---|---|---|---|---|
| h1_proxy_3b | 23,399 | 23,396 | 1.000 | 0.999 | 1.104 | 1.004 | 0.856（3/5） | 0.986（2/5） |
| h1_zfile_54k | 15,485 | 14,744 | 0.952 | 1.002 | 0.756 | 0.997 | 1.027（5/5） | 0.740（4/5） |
| h1tls_zfile_54k | 20,938 | 20,184 | 0.964 | 1.001 | 0.904 | 0.964 | 0.967（2/5） | 0.964（2/5） |
| h2c_zfile_54k | 22,298 | 21,467 | 0.963 | 1.000 | 0.766 | 0.991 | 1.240（5/5） | 0.956（2/5） |
| h2_zfile_54k | 24,789 | 23,949 | 0.966 | 1.000 | 0.803 | 0.975 | 1.189（5/5） | 0.934（4/5） |
| h3_zfile_54k | 53,043 | 52,291 | 0.986 | 1.000 | 0.988 | 1.001 | 0.923（1/5） | 0.993（0/5） |
| h1_pcfile_54k | 15,381 | 15,515 | 1.009 | 1.000 | 0.745 | 1.042 | 1.121（4/5） | 1.207（2/5） |
| h1tls_pcfile_54k | 20,753 | 20,850 | 1.005 | 1.002 | 0.957 | 1.034 | 0.921（0/5） | 0.943（1/5） |
| h2c_pcfile_54k | 24,237 | 23,933 | 0.988 | 1.000 | 0.711 | 0.989 | 1.259（5/5） | 0.825（1/5） |
| h2_pcfile_54k | 26,685 | 26,346 | 0.987 | 0.999 | 0.703 | 0.983 | 1.398（5/5） | 1.186（4/5） |
| h3_pcfile_54k | 53,662 | 53,438 | 0.996 | 1.000 | 0.891 | 0.973 | 1.038（5/5） | 1.009（3/5） |

- **キャッシュを使わない経路（h1_proxy_3b）の命令数は変わらない**（A/B 1.000、A/A 0.999。`runtime::io::File` に足した形
  `FileInner::Local` は、プロキシの経路では作られず、比べの分岐も増えない）。
- 圧縮結果の経路は命令数 −1.4〜−4.8%・サイクル数 −1〜−24%（HTTP/3 は −1%。3 つのキャッシュの当たりが全部ワーカーの索引になった）。
- 事前圧縮の兄弟の経路は、HTTP/2・HTTP/3 で命令数 −0.4〜−1.3%・サイクル数 −11〜−30%。**HTTP/1.1 の 2 ケースは命令数が
  +0.9%・+0.5% 増える**（A/A は 0.0%・+0.2%）。共有の表の引き（鍵のバイト列のハッシュ・シャードの読みロックの取得と解放・
  エントリの `Arc` の複製と破棄 = 原子的な読み書き 4 回）を、索引の引き（このスレッドの時刻・見回りの時刻の比べ・`RefCell` の
  借用・鍵のバイト列の比べ・`dead`・有効期限・世代の確かめ・`Rc` の複製と破棄）に置き換えた分で、命令は増えても原子的な操作が
  無くなり、サイクル数は −26%・−4%（A/A は +4%・+3%）。この 2 つのケースは兄弟の経路で 3 回引く（元・兄弟の表・兄弟の
  open_file_cache）。
- この組の rps は A/A でも 0.74〜1.21 と揺れ（同じ時間に機械の別の負荷があったと見る）、比べに使えない。命令数・サイクル数で
  判断する。

#### 静的配信（`--cases _file_`）、epoll

| ケース | 命令/要求 base | new | A/B 比 | A/A 比 | サイクル/要求 A/B 比 | A/A 比 | rps A/B 比（new の勝ち） | A/A 比（勝ち） |
|---|---|---|---|---|---|---|---|---|
| h1_file_3b | 10,532 | 10,429 | 0.990 | 0.998 | 0.846 | 0.887 | 1.057（3/5） | 1.113（2/2） |
| h1tls_file_3b | 15,222 | 15,099 | 0.992 | 1.003 | 1.012 | 1.023 | 0.986（1/3） | 0.888（3/5） |
| h2c_file_3b | 16,602 | 16,447 | 0.991 | 1.000 | 0.786 | 1.016 | 1.268（4/5） | 0.874（1/5） |
| h2_file_3b | 17,158 | 17,048 | 0.994 | 1.001 | 0.862 | 1.023 | 1.013（3/5） | 0.914（1/5） |
| h3_file_3b | 30,655 | 30,498 | 0.995 | 1.000 | 0.914 | 0.993 | 1.023（3/5） | 0.986（2/5） |
| h1_file_54k | 10,893 | 10,792 | 0.991 | 1.000 | 0.961 | 0.990 | 0.888（1/4） | 0.996（1/3） |
| h1tls_file_54k | 52,400 | 52,274 | 0.998 | 0.999 | 1.020 | 0.987 | 0.953（3/4） | 1.047（2/4） |
| h2c_file_54k | 16,458 | 16,222 | 0.986 | 1.001 | 0.977 | 0.972 | 0.977（0/5） | 0.991（3/5） |
| h2_file_54k | 50,357 | 50,140 | 0.996 | 1.001 | 0.991 | 0.992 | 0.979（0/5） | 0.951（2/5） |
| h3_file_54k | 277,375 | 277,148 | 0.999 | 1.000 | 1.045 | 1.001 | 0.967（1/5） | 1.025（4/5） |

命令数は A/A が ±0.3% の中で、A/B は全部のケースで減る（−0.1〜−1.4%）。サイクル数は h2c・h1 の 3 バイトで −15〜−21%。
この組の rps は A/A の回の全体が A/B の回の半分ほどに落ち（h1_file_3b が 67 万 → 33 万。同じ時間に機械の別の負荷があった）、
延びた回（期間の 1.5 倍を超えた）も 10 回出たので、比べに使えない。

#### 圧縮するルート・事前圧縮した兄弟のあるルートと h1_proxy_3b、epoll

| ケース | 命令/要求 base | new | A/B 比 | A/A 比 | サイクル/要求 A/B 比 | A/A 比 |
|---|---|---|---|---|---|---|
| h1_proxy_3b | 23,575 | 23,526 | 0.998 | 1.001 | 0.923 | 1.006 |
| h1_zfile_54k | 14,248 | 13,468 | 0.945 | 0.997 | 0.859 | 0.957 |
| h1tls_zfile_54k | 21,416 | 20,620 | 0.963 | 1.000 | 0.887 | 0.976 |
| h2c_zfile_54k | 22,033 | 21,220 | 0.963 | 1.000 | 0.815 | 1.010 |
| h2_zfile_54k | 24,790 | 24,007 | 0.968 | 1.000 | 0.865 | 1.014 |
| h3_zfile_54k | 52,893 | 52,081 | 0.985 | 1.000 | 0.974 | 0.995 |
| h1_pcfile_54k | 14,160 | 14,242 | 1.006 | 1.000 | 0.810 | 0.961 |
| h1tls_pcfile_54k | 21,224 | 21,240 | 1.001 | 1.002 | 0.829 | 1.007 |
| h2c_pcfile_54k | 23,961 | 23,685 | 0.989 | 1.000 | 0.747 | 0.998 |
| h2_pcfile_54k | 26,665 | 26,391 | 0.990 | 1.000 | 0.793 | 0.991 |
| h3_pcfile_54k | 53,629 | 53,346 | 0.995 | 1.001 | 0.937 | 1.023 |

io_uring と同じ形（h1_proxy_3b は変わらない。圧縮結果の経路は命令数 −1.5〜−5.5%、事前圧縮の兄弟の HTTP/1.1 は +0.6%・+0.1%、
HTTP/2・HTTP/3 は −0.5〜−1.2%。サイクル数は全部のケースで −3〜−25%）。rps は機械の別の負荷で A/A でも揺れたので載せない。

#### 多くの接続での処理量（wrk、ワーカー 8、512 接続、10 秒 × 7 周、交互）

暖まった小さいファイル（3 バイト。open_file_cache の当たり + `sendfile`・kTLS 無しの TLS）を、8 ワーカー（CPU 0-7）へ 512 接続
（wrk 6 スレッド、CPU 8-13）で。WSL2 の時計が 30 秒ごとに戻る（B-357）と、wrk はその瞬間に処理中の全接続を timeout と数える
（349〜509 件 ≒ 接続の数。28 回のうち 9 回・7 回。base・new のどちらにも出る）。下の中央値は、その回も含めた 7 周全部から取った
（timeout の数え以外の値はその回も正しい。ハーネスの集計〈timeout の回を外す〉では残る組が 0〜4 になるため）。

| バックエンド | ケース | rps base | new | 比 | new の勝ち | CPU µs/要求 base | new | ユーザー空間 µs/要求 base | new |
|---|---|---|---|---|---|---|---|---|---|
| io_uring | h1_file_3b | 469,772 | 459,058 | 0.977 | 1/7 | 15.37 | 15.23 | 5.00 | 4.86 |
| io_uring | h1tls_file_3b | 274,059 | 315,167 | 1.150 | 4/7 | 21.94 | 20.44 | 9.25 | 8.32 |
| epoll | h1_file_3b | 568,465 | 559,051 | 0.983 | 3/7 | 13.05 | 13.11 | 4.34 | 4.20 |
| epoll | h1tls_file_3b | 312,901 | 333,706 | 1.066 | 5/7 | 20.19 | 17.62 | 8.64 | 7.77 |

命令数/要求は h1_file_3b −0.8%・−1.3%、h1tls_file_3b −2.4%・−1.5%（io_uring・epoll）。ユーザー空間の CPU は全部で減り、
h1_file_3b（平文の `sendfile`）の rps の差 −2% はカーネルの時間（sys）の揺れの中（A/A でも sys/要求は ±5% 動く）。

#### メモリと fd（`alloc-stats` の dist ビルド、`veil_alloc_live_bytes`、`concentrate_connections = false`）

圧縮するルート（`/z/`）と事前圧縮した兄弟のあるルート（`/pc/`）にそれぞれ 4 KB のファイルを 1,000 個置き、h2c・64 接続・
gzip を受け付ける要求で全部の名前を接続ごとに 1 回ずつ求める（12 万 8 千要求。全ワーカーが全部のエントリを採る）。
キャッシュに入るのは open_file_cache 3,000（元 2,000 + 兄弟 1,000）・本体 3,000・圧縮結果 1,000・兄弟の表 1,000。
値は始めと、終わって 2.5 秒後の差（2 回とも同じ向き。表は 2 回の平均）。

| ワーカー | live_bytes の増え base | new | 差 | 開いた fd base（始め → 後） | new | VmRSS base（MiB） | new |
|---|---|---|---|---|---|---|---|
| 1 | 24.93 MB | 21.61 MB | −3.32 MB（−13%） | 9 → 3,009 | 9 → 3,009 | 40.9 | 36.4 |
| 8 | 28.59 MB | 30.76 MB | +2.18 MB（+8%） | 23 → 3,023 | 23 → 3,023 | 51.4 | 55.6 |

- fd の数は同じ（1 ファイルに 1 つのまま。ワーカーの索引は fd を増やさない）。
- ワーカー 1 つでは共有の表の分だけ減り（鍵を `Arc<[u8]>` 1 つにまとめ、エントリの重複した持ち物を除いた）、ワーカーを足すごとに
  索引の分（1 ワーカーあたり約 1.3 MB = 8,000 エントリ × 約 160 バイト: `Rc<Hold>`・本体の `Bytes` の持ち主・鍵 → 添字の表と
  詰めた並び）が増える。本体・圧縮結果の中身は共有の表の 1 つだけ（ワーカーごとに写さない）。

## 検査（aofish の WSL、最後のコードの差分 = 267c8358 に当てて。手元の機械では cargo を回していない）

3 回目の作り（試験の順を直した木。製品のコードは最後と同じ）での結果。fd の上限に当たった試験を分けた後の木（試験だけの
違い）では、変えた試験を両バックエンドで、`cache:: runtime::io` を 20 回ずつ、clippy・rustdoc を回し直す（下の注）。

| 検査 | io_uring（既定） | epoll |
|---|---|---|
| `cargo fmt --check` | 差分なし | — |
| `clippy --all-targets -D warnings` | `full`・`--no-default-features`・`full,api` 通る | `full,epoll` 通る |
| rustdoc（`full,api`） | 警告なし | — |
| 足した・直した試験（20 件） | 20 通る | 20 通る |
| 単体（`cache:: runtime::io`） | 212 通る・1 無視（`scan_time`） | 212 通る・1 無視 |
| 同上を 20 回続けて | 20 回とも通る | 20 回とも通る |
| 単体の全部 | 1,768 通る・1 無視 | 1,722 通る・1 無視 |
| 自己完結型 E2E（静的配信・キャッシュを含む） | 209 通る | 209 通る |
| B-624 の試験（`--nocapture`） | 通る・`B-624: not exercised` が出ない | 同じ |
| 直す前の形で落ちる（main に試験だけ） | B-690 の 2 件・B-624 の 1 件が落ちる（各票） | — |
| 3 回目の試験が 2 回目のコードで落ちる | 3 件とも落ちる（下） | — |
| 衝突・入れ直しの試験が変異体で落ちる | 6 つの変異体で、それぞれの試験が落ちる（下） | — |

3 回目の試験を 2 回目のコード（+ 試験用の数え）に当てた結果（どれも製品の振る舞いの違いで落ちる）:

- `a_purge_hands_its_releases_to_the_pool_once_per_scan_not_once_per_step`: `lookup 1: no submission in the middle of the scan`
  （left 1, right 0。2 回目のコードは見回りの 1 歩ごとに渡す）
- `a_table_handle_held_by_a_response_lets_go_of_the_other_siblings_when_it_leaves_the_index`: `the response keeps no other sibling's fd`
  （left 2, right 0）
- 上限が下がったときの試験の最初の形: `one lookup removed 591 entries`（2 回目のコードは入れるときに超えた分を全部外す）。分けた後の
  `a_lowered_bound_evicts_a_bounded_number_on_insert_and_the_next_lookup_trims_the_rest` も同じコードで落ちることを確かめる（下の注）

変異体（比べを 1 つ消す・置き換える）と落ちた試験:

| 変異 | 落ちた試験 | 落ち方 |
|---|---|---|
| open_file_cache の当たりで鍵を比べない | `two_names_on_one_index_hash_never_return_each_other` | `only a is cached, at b's position`（Some(1) / None） |
| 本体のキャッシュの当たりで鍵を比べない | `two_names_on_one_index_hash_never_return_each_others_body` | `b is not cached`（Some(b"A") / None） |
| 圧縮結果の当たりで鍵を比べない | `two_keys_on_one_index_hash_never_return_each_others_variant` | `b is not cached` |
| 圧縮結果の当たりで符号化を比べない | 同上 | `br 5 is not cached` |
| 兄弟の表の当たりで元の鍵を比べない | `two_originals_on_one_index_hash_never_return_each_others_siblings` | `a.js.br` と `b.js.br` の取り違え |
| 同じ版の入れ直しで長さを数え直さない | `a_watched_same_version_refresh_after_a_generation_bump_keeps_the_byte_count` | `with its length`（90 / 100） |

注（fd の上限で分けた後の木）: 結果は aofish の `veil-tmp/c5all.log`（手順ごとの行）・`c5r.log`（2 回目のコードで分けた試験が
落ちる）・`c5d.log`（変えた 3 件の試験を両バックエンド、`cache:: runtime::io` を 20 回ずつ、clippy 4 組・rustdoc）。

## 関連

- [B-621](../bugs/B-621-static-root-handles-owned-by-routes.md)・[B-690](../bugs/B-690-compressed-cache-counters-updated-outside-the-map-lock.md)・
  [B-624](../bugs/B-624-file-ident-reused-inode-after-delete-and-create.md)・F-157・F-240・F-272・F-321・B-191・B-348・B-349・B-496
