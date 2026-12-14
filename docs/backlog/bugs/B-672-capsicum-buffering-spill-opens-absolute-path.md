# B-672: FreeBSD の capability mode では、溜める応答をディスクへ溢れさせられない（退避先を絶対パスで開く）

**状態: 未着手（2026-12-13。B-628 の見直し 3 の作業で、コードの読みで見つけた。FreeBSD のゲストでは確かめていない。以前から）**

## 事象（コードの読み）

- 本文を溜めるルート（`[route.buffering]`）で、上流の応答の本文が `max_memory_buffer` を超え `disk_buffer_path` があると、
  `proxy_request_buffered`（`src/proxy/buffered.rs`）が `buffering::disk_buffer::write_to_disk`（`src/buffering/handler.rs`）で退避
  する。これは FS のプール（`offload`）で `std::fs::create_dir_all(<disk_buffer_path>/<xx>/<yy>)` と
  `OpenOptions::open(<絶対パス>)`（`create_new`・0600）を呼ぶ。読むのも（`read_from_disk`: `metadata`・`File::open`）、消すのも
  （`SpillFile` の `Drop`: `remove_file`）同じ絶対パス。
- FreeBSD の capability mode（`[security] capsicum_capability_mode = true` で `cap_enter` した後）は、パスで開く・作る系の
  システムコール（`open`・`mkdir`・`stat`・`unlink` のパス版）を `ECAPMODE` で断る。静的配信・設定と証明書の再読み込み・ログの日替わり
  は、`cap_enter` の前にディレクトリを開いておき `openat` 系で相対に開く（F-123・F-178・`init_static_dirfds`・`init_log_file_dirfd`）
  が、退避先のディレクトリは開いておく対象に入っていない（`src/entry.rs` の `cap_enter` の前の登録に無い）。
- 起動時・再読み込み時の検査（capability mode に入れない設定を断る・再読み込みを断る規則）にも、`disk_buffer_path` は無い。

## 利用者に見えること（読みからの推定）

- 退避が要る応答（`max_memory_buffer` を超える本文）ごとに、エラーのログ `Failed to write disk buffer: ... (os error 94)` が出て、
  クライアントは 502 を受ける（`BufferedBodyResult::Failed`。HTTP/1.1 は `Relay::Unanswered(502)`）。`max_memory_buffer` 以下の
  応答は今までどおり。
- 利用者向けの文書（[docs/guide/running.md](../../guide/running.md) の capability mode の注意書き・
  [docs/guide/compression-cache.md](../../guide/compression-cache.md) の `disk_buffer_path`）は、この制限を書いていない
  （capability mode で再起動が要る変更・入れない設定の一覧にも無い）。

## 確かめていないこと

- FreeBSD のゲスト（capability mode）で実際に 502 になるか、`create_dir_all` が既にあるディレクトリでも `ECAPMODE` になるか
  （`mkdir` の前の `stat` で断られる見込み）。B-628 の見直し 3 の作業では FreeBSD のゲストを使っていない。
- HTTP/2・HTTP/3 の溜める経路も同じ関数を使う（読みでは同じ形）。

## 案

- 起動時（`cap_enter` の前）に `disk_buffer_path` を作って開き、そのディレクトリの fd に対して `openat`/`mkdirat`/`unlinkat`
  （`O_RESOLVE_BENEATH`）で退避・読み・削除する（静的配信の dirfd と同じ形）。再読み込みで新しい退避先が増えたら、ほかの
  ディレクトリと同じく再読み込みを断る（`capability mode: ...; restart veil to apply this change`）。
- それまでの間は、利用者向けの文書の capability mode の注意書きに「`disk_buffer_path` は使えない（退避が要る応答は 502）」と書く
  か、起動時に警告する。
- 直すときは B-628 の見直し 3 の停止の待ち（`run_server` が溢れたファイルの削除の終わりを待つ）が capability mode で初めて
  通るようになるので、FreeBSD のゲストで停止まで確かめる（待つ側は `cap_safe_sleep` で眠る）。

## 関連

- F-123・F-178（capability mode の静的配信・再読み込み）・B-628（溢れたファイルの削除と停止の待ち）・B-321（退避先のファイルを
  `O_EXCL` で作る）
- 同じ読みで気づいたこと（確かめていない）: Landlock の書き込みの許可（`landlock_write_paths`）にも `disk_buffer_path` は自動では
  足されない（`src/entry.rs` が足すのはログのディレクトリ・UDS のパス・アップロードの一時ディレクトリ）。Landlock を有効にして
  退避先を許可に入れないと、同じく退避できない見込み。

## メタ

- 実装・仕様変更時は README と利用者向けドキュメントを同じ変更単位で更新する。規則・教訓は [docs/dev/](../../dev/README.md) へ書く（[AGENTS.md](../../../AGENTS.md) は不変の憲章で、書き換えない）。
- AI が生成する作業ログ・レポートは **`docs/artifacts/`** に置く（本バックログの個別 md は **仕様・チケット用**）。
