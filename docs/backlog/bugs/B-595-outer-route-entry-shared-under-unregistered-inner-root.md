# B-595: 登録されていない入れ子の File のルートの下を外側のルートの要求が開いたものを共有し、内側のルートの要求がヒットして配っていた

**状態: 修正済み（2026-12-09、[B-621](B-621-static-root-handles-owned-by-routes.md) で直した。最初の方式〈穴のあるルートの表と猶予〉は main に入る前に取り下げた。B-621 を参照）**

**優先度: P2**

2026-12-08 起票。B-582 の作業のレビュー（猶予の間の HTTP/2・HTTP/3 の側の確かめ）で見つけた。

## 事象

- Linux の HTTP/2・HTTP/3 の静的配信は、要求のルートの dirfd（`open_beneath_in_root`・`open_cached_in_root`）で開き、開いたものを
  共有のキャッシュ（open_file_cache・静的コンテンツキャッシュ）へ入れてよいかを `cache::resolve::is_strictest_root` で決める
  （B-321: 外側のルートの dirfd で開いたものは、内側のルートの封じ込めを経ていないので共有しない）。
- `is_strictest_root` は dirfd の表にある（登録済みの）ルートだけを比べた。入れ子の内側のルート（`/srv/public`）が登録されていない
  （B-431: 起動時にディレクトリを開けなかった。B-582 の後はリロードで外した直後も）と、外側のルート（`/srv`）の要求がその下を外側の
  dirfd で開いたものを「最も深いルートで開いた」と判定して共有した。
- 内側のルートの要求はキャッシュに当たると `sendfile_base_contains` だけで判定するが、外側の dirfd で開いたエントリは生のパス
  （`/srv/public/shared/secret.txt`）を持つので、内側のルートの下として通る。内側のルートの外（外側のルートの中）を指すシンボリック
  リンク（`public/shared -> ../private`）の先のファイルを、外側のルートの要求が先に求めていれば、内側のルートの要求（HTTP/1.1・
  HTTP/2・HTTP/3 の全部）が 200 で返した。外側のルートだけが配る場所（IP 制限・JWT 付き）のファイルが、内側の公開のルートから
  読めた（B-305・B-321・B-431 と同じ形の漏れ。B-431 が直したのはパスで開く経路〈HTTP/1.1・ルートを指定しない open〉だけ）。
- FreeBSD は登録されていないルートの下をそのルートへ封じ込めて開く（`security::capsicum` の `resolve_in`）ので起きない。他の OS は
  ルートの dirfd を使わない（全部 canonicalize の経路）。

## 原因

- `is_strictest_root(root, full_path)` が `strictest_root(full_path).is_none_or(|r| r == root)` だけで、B-431 の「登録されていない
  ルート」の集合を見なかった。B-431 はパスで開く経路（`any_root`）だけに集合の確かめを入れ、共有の判定には入れなかった。

## 修正

> 取り下げた最初の方式の記録（main には入っていない）。今の修正は [B-621](B-621-static-root-handles-owned-by-routes.md)。

- `src/cache/resolve.rs`（Linux）: `is_strictest_root` は、`root` が最も深い登録済みのルートであることに加えて、`root` と
  `full_path` の間に登録されていないルートが無いことも求める（`Table::shadows`。B-431 の `any_root` と同じ判定）。登録されていない
  ルートの集合は B-582 で dirfd の表と同じ値（`Table::holes`）に入ったので、表を 1 回読んで両方を見る。集合が空なら長さを 1 回
  見るだけ（原子変数の読み取りは増えない）。
- 外側のルートの要求は今までどおり外側の dirfd で開いて返す（外側のルートの方針では返してよい）。共有しないだけ。内側のルートの
  要求は canonicalize の経路で開き、正規化したパス（`/srv/private/secret.txt`）を内側のルートの正規化した基準で判定して 403。
- ホットパス: 静的配信で高速経路を使う要求ごとに、表の `holes` の長さを 1 回見る（表の読み取りは前からある 1 回）。登録されて
  いないルートがあるときだけ、その一覧を前方一致で見る。確保・syscall・ロックは増えない。

## 確認（2026-12-09、aofish の WSL2〈Linux 6.6〉、debug ビルド、`--features full`）

> 取り下げた最初の方式の記録（main には入っていない）。今の修正は [B-621](B-621-static-root-handles-owned-by-routes.md)。

| 試験 | 修正前（c010abca に試験だけを足したビルド） | 修正後 |
|---|---|---|
| 自己完結型 E2E `b595_entry_opened_by_an_outer_route_is_not_served_to_an_unregistered_inner_route`（`tests/standalone/static_root_reload_tests.rs`。内側のルート `site/pub` を読み取りの権限を外して〈`0311`〉登録させない。`pub/link -> ../private/secret.txt` を外側のルート〈`/*`〉の HTTP/2・HTTP/3 で求めた後、内側のルート〈`/inner/*`〉の全プロトコルで求める） | 失敗（`inner route: H1 returned 200 "top-secret", want 403`） | 通る |
| 単体 `cache::resolve::tests::b582_removed_nested_root_stays_unregistered_for_the_grace_period`（リロードで外した内側のルートの猶予の間、`is_strictest_root(外側, 内側の下)` が `false`、期限切れの後は `true`） | — （試験用の関数が無い） | 通る |

- 内側のルートを登録させない方法は、ディレクトリの読み取りの権限を外すこと（`open(O_DIRECTORY)` は `EACCES`、名前の解決・
  `canonicalize` は探索の権限で通る）。読み取りの権限が無くても開ける実行者（root）では内側のルートが登録されて試験にならないので、
  起動のログに「could not open static root」が無ければ飛ばす（aofish は一般の利用者で実行した）。

## 関連

- B-305・B-321・B-431・B-582
