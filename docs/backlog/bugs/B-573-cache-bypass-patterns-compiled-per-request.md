# B-573: `bypass_patterns` の glob を要求ごとに組み立て、組み立てられないパターンを黙って無視する

**状態: 修正済み（2026-12-07、fix/v0120-b494-cache-stores。B-494 の作業で見つけた）**

## 事象

- `CacheConfig::should_bypass` は、キャッシュを有効にしたルートの要求ごとに、全パターンで `glob::Pattern::new` を呼んでいた
  （解析とアロケーション。ホットパス絶対規則の「ルート単位の派生値は設定ロード時に解決する」に反する）。
- `Pattern::new` が失敗したパターンは `if let Ok` で黙って捨てていたので、`bypass_patterns = ["[z"]` のような書き損じは
  どのパスにも当たらず、除外したつもりのパスがキャッシュされた（利用者ごとの応答を除外するための設定が効かない）。

## 修正

- `CacheConfig` に `#[serde(skip)]` の `bypass_globs`（`cache` feature のとき `Vec<glob::Pattern>`）を足し、
  `resolve_bypass()` が設定ロード時に組み立てる。`build_backend` が、`resolve_store()` の前に、キャッシュを有効にした Proxy の
  ルート（`ProxyUpstream` と `[route.traffic] split` の分割先も `build_backend` を通る）で呼ぶ。File のルートはキャッシュの
  除外を見ない（`should_bypass` を呼ぶのは Proxy の `cache_lookup::request_key` だけ）ので呼ばない。キャッシュを使わない
  （`enabled = false`）ルートのパターンは見ない（要求の経路が呼ばない）。
- `should_bypass` は組み立て済みのパターンを順に当てるだけ（アロケーションなし。パスにだけ当て、クエリは見ない。B-428 のまま）。
  組み立てを忘れた設定（試験で手で作った `CacheConfig`）は `debug_assert_eq!` が捕まえる。
- 組み立てられないパターンは設定の誤りになる（`veil -t`・起動・リロードが拒む）:
  `route[N] (...): invalid cache bypass_patterns entry "[z": Pattern syntax error near position 1: invalid range pattern`。
- **挙動の変更**: これまで黙って捨てていた書き損じのパターンが誤りになる。v0.12.0 のリリースノートへ
  （F-339 の「v0.12.0 のリリースノートへ渡すもの」）、`compression-cache.md`（英日）・`examples/config.toml` に書いた。

## テスト

- 単体: `cache::config::tests::invalid_bypass_pattern_is_a_load_error`・`test_bypass_patterns`（組み立て済みで照合）、
  `config::loaded::b573_bypass_patterns_tests`（ルートの名前の付いた誤り・キャッシュを使わないルートは見ない）。
- 自己完結型 E2E: `cache_store_tests::b573_bypass_patterns_are_compiled_at_load`（除外に当たるパスは上流へ毎回行き、
  当たらないパスは 1 回だけ。`veil -t` が `[z` を拒む）。

## 関連

- B-428（パターンはパスだけに当てる）・B-494
