# F-358: BSD の VM のディスクで TRIM を常時効かせ、縮め直しを `bsd-vm.sh` の手順にする

**状態: 未着手**（2026-12-10 起票。ストレージ整理で分かったこと。担当は veil-proxy-73、利用者の指示）

## 背景

- `tools/qemu/bsd-vm.sh` が作る `boot.sh` の qcow2 の `-drive` には `discard=unmap` も `detect-zeroes=unmap` も付いていない。
  ゲストでファイルを消しても、ホストの qcow2 は縮まない（書いた分だけ育ち続ける）。
- 実測（2026-11-19 に縮めた FreeBSD x86_64 が 2026-12-09 に再び育っていた）:

  | イメージ | 縮める前 | ゲストで消したもの | 縮めた後 |
  |---|---|---|---|
  | FreeBSD x86_64 | 8.3G（11-19 は 4.4G） | `/root/veil-proxy/target` 4.9G・cargo のレジストリ 0.8G・`/lost+found` 0.3G・freebsd-update のキャッシュ 1.1G | 2.7G |
  | NetBSD x86_64 | 0.57G + scratch 5.9G | `/work/veil-proxy/target` 4.8G・`/work/cargo/registry` の cache と src・`/work/lost+found` | 0.53G + 0.94G |
  | OpenBSD x86_64 | 5.8G | `/usr/obj/veil-proxy/target` 3.9G・`/usr/obj/cargo/registry` の cache と src | 1.3G |
  | mac の aarch64 3 台 | 8.8G | 比較用の古い実行ファイル・`/lost+found`・pkgin のキャッシュ等 | 5.9G |

- 縮め直しは手作業だった: `discard=unmap,detect-zeroes=unmap` を付けた boot スクリプトの複製で起動 → ゲストでビルド物を消す →
  全ローカル FS をゼロ埋めして消す → 停止 → `qemu-img convert -c -O qcow2 -o compression_type=zstd`（backing があれば `-B`）→
  `qemu-img compare` → 差し替え → 起動確認。使った台本は `docs/artifacts/storage-cleanup-2026-12/vmreclaim.sh`（git 管理外）。
  手順の経緯は利用者のメモの縮小の記録にもある（2026-11-13・11-19・12-09 の 3 回）。
- `detect-zeroes=unmap` 無しでゼロ埋めすると、ゼロの書き込みがそのまま割り当てられて qcow2 が膨らむ（11-13 に経験）。

## 改修内容

1. `_write_boot`（native・Docker の両方、x86_64・aarch64 の両方）が作る qcow2 の `-drive`（ルートと、NetBSD x86_64 の
   `scratch.qcow2`）に `discard=unmap,detect-zeroes=unmap` を常に付ける。OpenBSD の install フェーズの miniroot（raw）には付けない。
2. ゲストの FS で TRIM を有効にする（provision の段で行い、既存のイメージには `reclaim` の段で行う）:
   - FreeBSD（UFS）: `tunefs -t enable`（マウント中は掛けられないので、シングルユーザー・読み取り専用で。または
     `/etc/fstab` に `trim` を足す方法があるかを確かめる）。
   - NetBSD（FFS）: `/etc/fstab` の `/` と `/work` に `discard` を足す。virtio の ld(4) が discard を通すか、WAPBL（`log`）と
     併用して問題が無いかを先に確かめる。
   - OpenBSD: vioblk に TRIM が無いので対象外（3. のゼロ埋めで縮める）。
3. `bsd-vm.sh <os> <arch> reclaim [ゲストのパス…]` を足す: 停止中から `discard=unmap,detect-zeroes=unmap`・少ないメモリで起動 →
   指定のパス（既定は `${GUEST_ROOT}/target` と cargo のレジストリの cache・src）を消す → ローカルの UFS/FFS を全部ゼロ埋めして
   消す → 停止 → zstd の qcow2 へ変換（backing があれば保つ）→ `qemu-img compare` → 差し替え → 起動して SSH を確認 →
   元のイメージを消す。変換の出力の空きが無ければ始めない。
4. `tools/qemu/README.md` に `reclaim` と、TRIM が効く OS・効かない OS を書く。

## 落とし穴（2026-12-09 の作業で踏んだもの）

- ゲストの背景の `sh`（`nohup`）は NetBSD で `PATH` に `/sbin` が無く、`mount` が見つからずにゼロ埋めが飛んだ。
  ゲストの台本の先頭で `PATH` を明示する。
- `( cd "$W" && nohup bash boot.sh > log 2>&1 & )` の形はサブシェルが呼び出し元の標準出力を握ったままになり、`| tail` が
  VM の停止まで終わらない。`( … ) > log 2>&1 < /dev/null &` にする。
- 長いゼロ埋めは SSH の切断で止まらないよう、ゲストの中で `nohup` で走らせ、完了の印をログから待つ。
- 走っている bash の台本を書き換えると、bash が続きを読み直して壊れる。
- 1 台ずつ（この端末は RAM 11G。NetBSD x86_64 は既定 7G なので保守の起動は 2G に下げる）。mac も QEMU は 1 台ずつ。
- OpenBSD x86_64 の `/usr/obj` 7.5G のゼロ埋めは約 80 分（1.6MB/s）かかった。ほかの OS は数分。

## 受け入れ条件

- FreeBSD・NetBSD のゲストで 1GB のファイルを書いて消すと、ホストの qcow2 の割り当て（`du`）が元に戻る。
- `reclaim` で 3 OS × 2 アーキのイメージが縮み、`qemu-img compare` が一致し、起動して `unit`・`e2e` が通る。
- discard を常設しても、ゲストでのビルド・E2E の時間が目に見えて悪化しない（変更の前後で 1 回ずつ測る）。

## 依存・関連

- [F-359](F-359-qemu-bsd-vm-disposable-build-disk.md)（ビルド物を使い捨てのディスクへ分ける）と組み合わせると、OS 本体のディスクは
  ほとんど育たなくなり、`reclaim` はまれにしか要らない。
- B-82（NetBSD x86_64 のスクラッチディスク）、[F-176](F-176-qemu-netbsd-parity.md)。
