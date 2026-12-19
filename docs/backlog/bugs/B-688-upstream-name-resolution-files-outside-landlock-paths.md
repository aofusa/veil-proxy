# B-688: 上流とヘルスチェックの名前解決が、リンクの先・名前の付け替えで置き換わった名前解決のファイルを Landlock の中で読めない

**状態: 未着手（2026-12-14 起票。[F-345](../features/F-345-landlock-narrow-ruleset-for-outside-threads.md) の 3 回目の見直しで、制御プレーンの
名前解決だけを直したときに分けた。F-345 より前からある。データプレーン）**

## 事象

上流のホスト名の名前解決（ワーカーが offload のプール `veil-fs-offload` へ頼む）とヘルスチェックの名前解決（自分のスレッド）は、全体の
Landlock の ruleset（`landlock_read_paths`）の中で `getaddrinfo` を呼ぶ。Landlock はパスの規則を、許可のパスを開いた先（シンボリックリンクを
辿った先）の inode に付け、開くファイルも辿った先の実体で判定する。そのため、次の 2 つの構成で名前解決のファイルを読めない。

1. **既定の一覧と systemd-resolved のホスト**: `/etc/resolv.conf` は `../run/systemd/resolve/stub-resolv.conf` へのリンク。既定の
   `landlock_read_paths`（`/etc`・`/usr`・`/lib`・`/lib64`）はリンクの名前の `/etc` を覆うが、先の `/run/systemd/resolve` を覆わない。
   起動の直後から、上流とヘルスチェックの名前解決で `/etc/resolv.conf` を開けない（EACCES）。
2. **同梱の一覧（ファイルそのもの）**: Linux のパッケージ（`packaging/defaults/security/linux-package.toml`・`linux-user.toml`）・
   コンテナ（`linux-container.toml`・`packaging/container/config.toml`）・Kubernetes（`deploy/kubernetes/base/config.toml`）・Helm は
   `/etc/resolv.conf`・`/etc/hosts`・`/etc/nsswitch.conf` をファイルで挙げる。規則は起動のときの inode に付くので、ファイルが名前の
   付け替え（新しいファイルを書いて `rename`。systemd-resolved・NetworkManager・resolvconf はこうする）で置き換わると、新しいファイルを
   読めない。リンクの先へも付くので、systemd-resolved のホストでは DNS の設定が変わった（ネットワークの切り替え・DHCP の更新）後から読めない。

libc は読めない名前解決のファイルを「無い」として扱い、黙って既定へ落ちる:

- `/etc/resolv.conf`: glibc（`__resolv_conf_load`）も musl（`__get_resolv_conf`）も、EACCES を ENOENT と同じに扱い、既定のサーバ
  `127.0.0.1:53` へ問い合わせる。そこに DNS が無いホストでは、ホスト名の上流とヘルスチェックの名前解決が全部失敗する（応答の無い間の
  待ちも入る）。ログには名前解決の失敗が出るだけで、Landlock が理由だとは分からない。
- `/etc/hosts`: glibc の `files` は開けないと UNAVAIL を返して次（`dns`）へ進むので、`/etc/hosts` だけにある名前が引けない。
- `/etc/nsswitch.conf`: glibc は組み込みの既定（`hosts: dns [!UNAVAIL=return] files`）を使う。

制御プレーンの名前解決（VDS のサーバ・ACME の `directory_url`）は F-345 の 3 回目の見直しで、全体の ruleset でなく専用の ruleset
（名前解決の読む場所の読み取りだけ。リンクの先のディレクトリを含む）の下で引くようにしたので、この事象は無い。

## 影響

- Landlock を有効にした Linux で、ホスト名の上流・ヘルスチェックを使う構成。1 は既定の一覧のまま systemd-resolved のホスト（Ubuntu・
  Fedora の既定）で動かすとき、2 は同梱の設定で動かし、名前解決のファイルが名前の付け替えで置き換わるとき（1 回目の置き換えの後から）。
- F-345 より前からある（全体の ruleset の中の名前解決は前からこの形）。

## 案（決めること）

- **一覧と警告**: 既定の一覧と同梱の一覧に、名前解決のファイルの実体を置くディレクトリ（`/run/systemd/resolve` など）を足す（同梱の
  一覧はファイルでなくディレクトリにする）。さらに、起動時と `veil -t` が、名前解決のファイルの実体（リンクを辿った先）を許可が覆うかで
  判定して、覆わなければ警告する（F-344 の鍵の警告と同じく実体のパスで比べる。リンクの名前の祖先だけを見ると 1 を見逃す）。
  ファイルを挙げた項目には、名前の付け替えで読めなくなることも警告する。利点は小さい変更で済むこと。欠点は、許可が広がる（ワーカーが
  `/run/systemd/resolve` を読める）ことと、運用者が一覧を絞ると同じことが起きること。
- **名前解決のスレッドに専用の ruleset**: F-345 の制御プレーンの名前解決と同じく、名前を引くスレッドに、全体の ruleset でなく専用の
  ruleset（`/etc`・`/usr`・`/lib`・`/lib64` と、名前解決のファイルの実体がその外にあればそのディレクトリと、`landlock_read_paths` の
  読み取りだけ。`security::landlock_confine_resolver_thread` の ruleset）を掛け、上流とヘルスチェックの名前解決をそのスレッドで行う。
  offload のプールはファイルの操作も受けるので、名前解決だけを別のスレッド（またはプール）へ分ける必要がある。ワーカーの名前解決の
  経路（キャッシュの外れ・`runtime::dns`）は要求の経路に近いので、余計な受け渡し・待ちを増やさないことを計測で確かめる。
  利点は `landlock_read_paths` に依らないこと。
- どちらでも、試験は F-345 の `security::landlock_resolver_tests` の形（子プロセスで、リンクの先のファイルを名前の付け替えで置き換えた後に
  読める）と、systemd-resolved の形のリンクを持つ一時ディレクトリでの E2E。
