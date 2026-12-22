# B-810: URL の userinfo がホスト名の一部として名前解決に渡る（資格情報が DNS の問い合わせに乗り得る）

**状態: 未着手（2026-12-22 起票。チケットだけ）**。優先度 P3。

## 内容

- 見つけた所: B-806 の作業（2026-12-22）。
- URL の userinfo（`token@h`・`user:pw@cp:8443`）がホスト名の一部として名前解決に渡る（資格情報が DNS の
  問い合わせに乗り得る）。対象は `vds.server`・OTLP の `endpoint`・上流の `url`。userinfo は認証に使われないので、設定の検査で、
  中身を写さない文で断る案。受け入れる形が変わるので別の票で扱う。場所: `ProxyTarget::parse`・`ctrl_http::parse_url`・
  `otel::parse_endpoint`。
- 見直しの読み: `https://user:pw@cp:8443` は `ctrl_http::parse_url`・`otel::parse_endpoint`（`rsplit_once(':')`）を通り、host = `user:pw@cp` が
  名前解決に渡る。断るのは、ポートを省いたときと上流の `ProxyTarget::parse` だけ。musl は `@` を含む名前を問い合わせの前に
  断る見立て（未確認）なので、DNS に乗るのは主に glibc のビルド。接続は成立しない（設定の誤りが前提）。
