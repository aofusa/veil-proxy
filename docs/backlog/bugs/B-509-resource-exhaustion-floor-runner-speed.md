# B-509: container_security の resource_exhaustion が、文書の目安（64MB）より小さい 32m の段の OOM kill も失敗に数え、速いランナーに当たった回だけ、このフェーズで chaos-extended が落ちる

**状態: 完了（2026-11-29 起票・完了。main 11312fca〈fix/b509-resource-exhaustion-floor〉。週次の chaos-extended が a8d0cccc で落ち
〈run 46205456350 の 1 回目〉、失敗したジョブだけを再実行すると通った。直した後の nightly〈run 46268480621〉で確かめた）**

## 事象

- 2026-11-29 の週次（container-security-nightly の chaos-extended、a8d0cccc）で、resource_exhaustion の 32m の段が OOM kill
  （exit 137）になり、`failed phases: resource_exhaustion` で落ちた。失敗したジョブだけを再実行すると、同じコミットで 32m も ok だった。
- その 32m の段は、20 秒の負荷を通して他の段と同じ rps で応答した（119,611 要求。wrk のソケットのエラーの行が無い）。OOM kill は
  負荷の終わりか後に起きた。
- chaos-extended が resource_exhaustion のフェーズまで進んだ回の記録（ジョブのログ。wrk の rps は成果物のレポートにだけあり、成果物は
  30 日で消えるので 10-31 以降だけ。10-31 の分も 2026-11-30 22:42 UTC に消える）:

  | 日時（UTC） | コミット | イメージのビルド | 48m | 32m | wrk の rps（5 段） |
  |---|---|---|---|---|---|
  | 2026-11-29 00:14（1 回目） | a8d0cccc | 536 秒 | ok | **oomkill** | 5,912〜5,996 |
  | 2026-11-29 01:01（再実行） | a8d0cccc | 789 秒 | ok | ok | 2,211〜2,238 |
  | 2026-11-21 | 192edb00 | 777 秒 | ok | ok | 2,188〜2,229 |
  | 2026-11-07 | 43c8045a | 653 秒 | ok | ok | 2,459〜2,605 |
  | 2026-10-31 | ac5fc862 | 785 秒 | ok | ok | 1,572〜1,642 |
  | 2026-10-27 16:21 | ed6acd84 | 640 秒 | ok | ok | – |
  | 2026-10-27 15:45 | 92a92c49 | 565 秒 | ok | **oomkill** | – |
  | 2026-10-27 14:52 | c33710a3 | 721 秒 | ok | ok | – |
  | 2026-10-27 08:17 | cc6fed0e | 620 秒 | ok | ok | – |
  | 2026-10-27 07:36 | b68ab924 | 755 秒 | ok | ok | – |
  | 2026-10-27 06:44 | e0c3e4a9 | 821 秒 | ok | ok | – |
  | 2026-10-24 21:26 | cc6885bf | 635 秒 | ok | ok | – |
  | 2026-10-24 10:17 | a3b82c27 | 733 秒 | ok | ok | – |

  2026-11-14（77160e9e、522 秒）と 10-10（30ff117f、612 秒）はイメージのビルドの中の単体テストで止まり、10-17（60999877）は TLS の
  証明書が無く run.sh がフェーズの前に止まった（どれも表の外）。表の中で chaos-extended は他に 2 回落ちたが、別のフェーズだった
  （10-27 14:52 は full_features_security・admin_security・metrics_probe、10-27 07:36 は pumba。どちらも resource_exhaustion は ok）。
- 32m の OOM kill は、イメージのビルドが速かった（536・565 秒。他の 11 回は 620〜821 秒）ランナーの 2 回だけ（11-29 の 1 回目は週次、
  10-27 15:45 は手動の実行）。48m 以上は 13 回とも ok（11-29 の 1 回目の速いランナーでも 48m は 5,996 rps で ok）。
- 11-29 の 1 回目は、どの段でも wrk の rps が再実行の約 2.7 倍だった（ランナーのイメージは同じ ubuntu-26.04 20261122.9.1）。表の rps は、
  コミットの違う回まで含めると 1,572〜5,996（約 3.8 倍）。

## 原因

- `--cpus 0.25` は CPU の時間の割合を絞るだけなので、同じ時間で処理できる TLS の量はランナーの CPU で変わる（11-29 は同じコミットで
  2.7 倍）。32m の段の OOM kill は、速いランナーに当たった回だけ起きた。何がメモリを押し上げたか（仕組み）はまだ測っていない。wrk の
  rps と平均の遅れから見た処理中の要求は、11-29 の速い回も遅い回も約 240 で（11-21 も同じ。10-31・11-07 は約 130〜150）、同じコミットで
  処理中のデータが増えたとは言えない。この修正で段ごとに書くようにした cgroup の内訳（`anon`・`sock`・`memory.events`）で見る。
  直した後の実行（2026-11-29 13:52、11312fca、rps 6,250〜6,873 のさらに速いランナー）では 32m も ok で、`anon` は全段 20MiB 前後、
  `sock` は 128m・96m の約 15MiB に対して 64m 以下は 2.7〜7.9MiB、32m の `memory.peak` は 28.0MiB（上限まで 4MiB）で、上限には当たって
  いなかった（`limit_hits=0`）。速いランナーでも毎回は落ちない。
- コードの退行ではない（同じコミットの再実行と 11-21 の 192edb00 は、rps も結果も同じ）。
- 判定（`tools/container_security/chaos/resource_exhaustion_chaos.sh`）は、どの段の OOM kill も findings に数えていた。一方、利用者向けの
  目安（`docs/guide/ja/performance.md` の「64MB のコンテナで TLS のアイドル接続 600 本と処理中の 400 接続を維持できます」。英語は
  `docs/guide/performance.md`）は 64MB で、それより小さいコンテナは `[security] max_concurrent_connections` で上限を設けるように
  書いている。試験の設定（`docker/assets/conf.d/config.toml`）は上限を設けないので、48m・32m の段は目安の外の大きさになる。
  [B-101](B-101-tls-connection-memory-footprint.md)（2026-10-10）も 32MB の kill を「想定どおり」としていた。
- 同じ判定の穴（直す）:
  - `OOMKilled` を panic より先に見ていたので、panic の後に OOM kill になった段は oomkill に数えた（下限を足すと panic が NOTE に隠れる）。
  - 起動に失敗した段のうち OOM kill でないもの（`startup=fail runtime=exited`。起動の時の panic を含む）、起動した後に OOM kill でなく
    終わった段（`startup=ok runtime=exited`。SIGSEGV のようにログに panic の文が出ない終わり方）、コンテナを作れなかった段
    （`runtime=n/a`）は、どの段でも findings に数えていなかった（起動の時の OOM kill は `runtime=(panic|oomkill)` の grep で数えていた）。
  - wrk の結果を見ず、負荷の後に応答するかも確かめなかった（wrk が走らなくても、veil がハングしても ok になった）。
  - 状態を負荷の直後に、状態と終わり方を別々の `docker inspect` で読んだので、負荷の後の OOM kill（11-29 の 32m はこれ）を取り逃し得た。
    docker の `OOMKilled` はコンテナの終了と別のイベントで立つので、遅れれば `exited` に数え得た。
  - panic の検出は `docker logs | grep -q` で、`pipefail` の下では grep が先に終わると一致を取りこぼし得た。正規表現の `abort` は
    veil の起動の拒否（"Server startup aborted"）にも当たった。

## 直し方

- 下限 `RX_MEMORY_FLOOR`（既定 `64m`。利用者向けの目安と同じ。単発〈`SKIP_RESOURCE_EXHAUSTION_SWEEP=1`〉の既定はその段〈`RX_MEMORY`〉）を
  足す。下限より小さい段で合否に数えない（`NOTE:` の行〈境目の記録〉にする）のは、負荷をさばいた後（wrk の要求が 1 以上）のメモリの
  枯渇だけ: OOM kill（`OOMKilled` か終了コード 137）と、cgroup の上限に当たった（`memory.events` の `max` が 1 以上）うえで負荷の後に
  応答しないこと（`runtime=hang`）。`RX_MEMORY_FLOOR=32m` で前の厳しさに戻せる。
- それ以外は段によらず findings: panic、起動の失敗（負荷が無いのでランナーの速さに依らない。前は起動の時の OOM kill だけ数えていた）、
  それ以外の終了、メモリの割り当ての失敗（Rust の `memory allocation of N bytes failed`。cgroup の上限は割り当ての失敗でなく OOM kill に
  なる）、要求を 1 件もさばかずに止まること（負荷の前や、負荷の間の要求が 0 のままの OOM kill）、負荷を掛けられないこと（wrk が走らない・
  負荷の間の要求が 0。`runtime=noload`）、負荷の後の確認を走らせられないこと（`runtime=noprobe`）、コンテナを作れないこと。panic は
  ログを読んでから、Rust の panic・異常終了の文と segfault の語（`panicked`・`RUST_BACKTRACE`・`fatal runtime error`・
  `overflowed its stack`・`segfault`・`Segmentation fault`）で探し、`OOMKilled` より先に見る。
- 負荷の後、`RX_SETTLE_SECS`（既定 3 秒）の間 0.5 秒ごとに状態を見る。負荷をさばいてまだ動いていれば、1 本の接続の 2 秒の wrk で
  応答を確かめ、応えなければ 1 回だけやり直す（どこかの回の要求が 0〈wrk 4.x の `unable to connect` を含む〉なら `hang`、どの回も wrk が
  結果を書かなければ `noprobe`）。終わり方は、メモリの記録を止めた後に 1 回の `docker inspect` で読んだ状態・`OOMKilled`・終了コードで
  決める。
- 起動した段の行に、wrk の要求の数（`reqs`）と rps と、コンテナの cgroup v2 から `RX_SAMPLE_INTERVAL`（既定 0.2 秒）ごとに採ったメモリの
  最大を書く: `memory.stat` の `anon`・`sock`（`anon_max`・`sock_max`）、`memory.events` の `max`（`limit_hits`。上限に当たって回収した
  回数）・`oom_kill`。`memory.peak`（`cg_peak`。ページキャッシュを含む）は cgroup が残っている段だけ。コンテナが止まると cgroup が先に
  消えるので、OOM kill の段の値は最後に採れた分（下限）になる。合否に使うのは、下限より小さい段の無応答を見分ける `limit_hits` だけ
  （他は下限からの余裕と、ランナーの速さによる差を見るため）。cgroup の場所はホストの `/proc/<PID>/cgroup`（`0::<パス>`。パスにコンテナ
  の ID があるものだけ）で引き、引けなければ docker の systemd（`system.slice/docker-<id>.scope`）と cgroupfs（`docker/<id>`）の既定の
  置き場所を見て、無ければ `mem=n/a`。GitHub のランナーは docker の `cgroup-parent` が `/actions_job` なので、引けるのは `/proc` の方だけ。
- GitHub Actions では、NOTE と `mem=n/a` を `::warning`、findings を `::error` の注記にも出す（緑のジョブのログの NOTE は見落とす）。
  NOTE があるときの最後の行は `resource_exhaustion: ok (notes=N)`。
- findings があるときは `resource_exhaustion: FAIL (findings=N)` の行を書く（`ok` の行が無いだけだと、レポートの別の行の語で skipped に
  数えられ得る。[B-506](B-506-container-security-summary-misses-phases.md) の懸念）。この台本が受け付けない大きさの書き方（`64mib`・
  `1.5g` 等。docker は受け付ける）も `resource_exhaustion: FAIL (invalid memory value: …)` の行にする。

## 確かめたこと

- 手元（docker 無し）: 模擬の docker（段ごとに結末を決め、偽の cgroup の `memory.stat`・`memory.events`・`memory.peak` を負荷の間に
  上げ下げする）で、本物の台本と `lib/report.sh` の集計を 45 の場合で回し、全部が期待どおりだった:
  - 全段 ok → passed。11-29 の再現（32m の OOM kill）→ NOTE の行と `ok (notes=1)` で passed。
  - 負荷の 0.8 秒後の OOM kill → 32m は NOTE、64m は failed（模擬の探りはすぐ返るので、`RX_SETTLE_SECS=0` の対照では 64m でも ok に
    なった。本物の 2 秒の探りなら、探りの後に読む状態でも捕まる）。探りに応えた直後の OOM kill → 32m は NOTE、64m は failed。
  - `OOMKilled=false` の exit 137 → oomkill。負荷をさばいた後に探りに応えない（0 要求・`unable to connect`・0 要求と docker の失敗を
    どちらの順でも）→ 上限に当たった 32m は NOTE（`hang`）、64m は failed。上限に当たっていない 32m と、cgroup を見つけられない 32m は failed。
  - どの段でも failed: panic の後の OOM kill・動いたままの panic・起動の時の panic・起動の拒否（"Server startup aborted" は panic でなく
    起動の失敗）・起動の時の OOM kill と終了・起動した後の SIGSEGV・メモリの割り当ての失敗・負荷の前の OOM kill（wrk の
    `unable to connect`）・負荷の間の要求が 0 のままの OOM kill・負荷の間の要求が 0（探りに応える・応えない）・wrk が走らない・
    探りの wrk が 2 回とも走らない・コンテナを作れない。
  - cgroup が無い → `mem=n/a`。cgroupfs の置き場所。`RX_MEMORY_FLOOR=32m`・`48M`・`080m`（8 進数に読まない）・`64mib`（FAIL の行）。
    単発の段（既定の下限はその段・`RX_MEMORY_FLOOR=64m` なら NOTE）。`SKIP_RESOURCE_EXHAUSTION=1` → skipped。
  - `GITHUB_ACTIONS=true` で `::warning`・`::error` の行が標準出力にだけ出る（レポートには入らない）。採ったファイルが残らない。
- 手元の本物の cgroup v2: `systemd-run --user --scope` の中の 24 MiB を持つ python の PID を模擬の docker に返させ、`/proc/<PID>/cgroup`
  から引いたスコープで `anon_max=26.8MiB`（カーネルの `anon` 28,119,040 バイトと一致）・`sock_max=0.0MiB`・`limit_hits=0`・`oom_kill=0`・
  `cg_peak=27.1MiB` を書いた。返す ID をパスに無いものにすると `/proc` の方を使わず `mem=n/a` になった。
- 変更は Claude のレビューのワークフロー（2 回。シェルの挙動・合否の方針・事実と文書の突き合わせ）で見て、指摘はコードと GitHub で
  確かめてから当てた（Gemini はクォータ切れ）。
- GitHub のランナー: main へ入れた後に container-security-nightly を `run_extended=true` で手で回した（run 46268480621、11312fca。
  chaos-extended は job 141363766823 で success）。5 段とも ok で `resource_exhaustion: ok`、suite_summary も passed（19 passed・0 failed）。
  イメージのビルドは 599 秒、rps は 6,250〜6,873（11-29 の 1 回目より速い）で、32m も ok だった。各段の行に `reqs`・`rps`・`anon_max`
  （19.6〜21.1MiB）・`sock_max`（2.7〜14.9MiB）・`limit_hits=0`・`oom_kill=0`・`cg_peak`（28.0〜38.3MiB）が出て、`/actions_job` の下の
  コンテナの cgroup を `/proc/<PID>/cgroup` で引けた（`mem=n/a` の注記は出なかった）。探りは全段で 1 回目に応え、フェーズは 145 秒
  （直す前の 11-29 の再実行は 120 秒）。NOTE と注記の経路は全段 ok なので通らず、模擬の場合でだけ確かめた。

## 受け入れ条件

- 下限より小さい段の、負荷をさばいた後の OOM kill と、上限に当たったうえでの無応答で resource_exhaustion が failed にならず、レポートに
  `NOTE:` の行が、GitHub Actions の実行のページに警告の注記が残る。
- 下限以上の段のそれらと、どの段でも panic（OOM kill の前の panic も）・起動の失敗・それ以外の終了・割り当ての失敗・要求を 1 件も
  さばかずに止まること・負荷を掛けられないこと・負荷の後の確認を走らせられないこと・コンテナを作れないことで failed になる。
- nightly の chaos-extended の起動した段の行に `reqs`・`rps`・`anon_max`・`sock_max`・`limit_hits`・`oom_kill` が出る。

## 残件・案

- 下限より小さい段を `[security] max_concurrent_connections` を付けた設定で回し、文書の「さらに小さなコンテナでは
  `[security] max_concurrent_connections` で上限を設けてください」を確かめる（その設定の段の OOM kill は findings に戻せる）。
- chaos-extended にも、daily の suite と同じように集計を実行のページへ書く手順（`Publish suite summary`）を足すか。
- OOM kill の段の `limit_hits`・`oom_kill` は、親の cgroup（GitHub では `/actions_job`）の `memory.events` の差で採れば消えない（他の
  コンテナの分も入る）。

## 関連

- [B-101](B-101-tls-connection-memory-footprint.md)（同時 TLS 接続あたりのメモリ。32MB の kill は想定どおりとした）
- [F-68](../features/F-68-resource-exhaustion-tests.md)（リソース枯渇テスト）
- [B-506](B-506-container-security-summary-misses-phases.md)（集計の漏れ）
