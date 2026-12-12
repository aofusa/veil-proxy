# F-359: BSD の VM のビルド物を使い捨てのディスクへ分ける

**状態: 未着手**（2026-12-10 起票。ストレージ整理で分かったこと。担当は veil-proxy-73、利用者の指示）

## 背景

- BSD の VM のディスクが育つ原因のほとんどは、ゲストの中のビルド物（`target`・cargo のレジストリ・ビルド中の一時ファイル）だった。
  2026-12-09 の整理では、ゲストで消したもののうち `target` だけで FreeBSD x86_64 4.9G・NetBSD x86_64 4.8G・OpenBSD x86_64 3.9G。
- いまはビルド物が OS と同じディスクにある（FreeBSD `/root/veil-proxy`、OpenBSD `/usr/obj/veil-proxy` と `/usr/obj/cargo`。
  NetBSD x86_64 は 2 台目の `scratch.qcow2`（`/work`）にあるが、そこには `/usr/pkg` と pkgin の DB も移してあるので（B-82）、
  捨てられない）。消しても qcow2 は縮まないので、縮めるにはゲストを起動してゼロ埋めし、変換し直すしかない（F-358）。
- mac の FreeBSD・NetBSD aarch64 は base＋overlay の形で、ビルド物は overlay に溜まる。`reset` で overlay を作り直すと、
  OS の設定（パッケージ・rustup）も消える。

## 改修内容

1. `bsd-vm.sh` が VM ごとに使い捨てのビルド用ディスク `build.qcow2`（qcow2、仮想 30G 程度、中身は空から育つ）を作り、
   `-drive` に足す（`discard=unmap,detect-zeroes=unmap` 付き。F-358）。ゲストからの名前は FreeBSD `vtbd1`、
   NetBSD は x86_64 が `ld2`（`ld1` は `scratch.qcow2`）・aarch64 が `ld1`、OpenBSD `sd1`。OpenBSD の install フェーズは付けない。
2. provision（と既存のイメージの初回の `up`）で、ゲストがこのディスクを初期化して `/build` にマウントする
   （`/etc/fstab` に足す。`noatime`。捨てるディスクなので、ゲストのビルドが速くなるなら非同期のマウントも測って選ぶ）。
   初期化の手順は OS ごと（FreeBSD `newfs -U`、NetBSD は `_netbsd_init_scratch` と同じ disklabel＋newfs、OpenBSD は
   `fdisk`/`disklabel` の自動配置＋`newfs`）。
3. ビルド物を `/build` へ置く: `GUEST_ROOT` の既定を `/build/veil-proxy` に、`CARGO_HOME` を `/build/cargo`、`TMPDIR` を `/build/tmp` に
   する（ソースは `sync` で毎回送り直すので、ソースごと捨ててよい）。rustup とツールチェインは OS のディスクに残す。
   `GUEST_ROOT` を前提にしたほかの台本（`tools/qemu/fbsd-capmode-e2e.sh` の `VEIL_BIN` の既定など）も直す。
4. 初期化した直後の空のディスクをホストに `build-empty.qcow2`（数 MB）として取っておき、
   `bsd-vm.sh <os> <arch> wipe-build` で、停止中に `build.qcow2` をそれで置き換える（ゲストを起動しない・一瞬で終わる）。
   起動中なら断る。
5. `tools/qemu/README.md` に、ディスクの役割（OS／ビルド）と `wipe-build` を書く。ビルドが要らなくなったら `wipe-build`、
   OS のディスクの縮め直しは F-358 の `reclaim`、と使い分けを書く。

## 受け入れ条件

- 6 台（3 OS × 2 アーキ）で `sync`・`build`・`unit`・`e2e` が `/build` の上で通る。
- `wipe-build` の後、`build.qcow2` の大きさが `build-empty.qcow2` と同じになり、次の `sync`・`build` で元どおり使える。
- ビルドを繰り返しても OS のディスク（`disk.qcow2`・mac の overlay）がほとんど育たない（ビルドの前後で `du` を比べる）。
- ゲストのビルドの時間が悪化しない（変更の前後で同じ版を 1 回ずつ。非同期のマウントを選ぶならその効果も）。
- 既存のイメージ（ビルド用ディスクの無い VM）で `up` すると、ディスクを足して初期化する（作り直しを求めない）。

## 依存・関連

- [F-358](F-358-qemu-bsd-vm-trim-and-reclaim.md)（TRIM の常設と `reclaim`）。両方を入れると、ビルド物は `wipe-build` で一瞬で消え、
  OS のディスクは TRIM で育たない。
- B-82（NetBSD x86_64 の `scratch.qcow2` に `/usr/pkg` を移した理由）、[F-176](F-176-qemu-netbsd-parity.md)。
- 利用者の規則: mac の VM の資材は作業ディレクトリの `qemu-images`（`VEIL_QEMU_DIR`）の中だけ。`build.qcow2` と
  `build-empty.qcow2` もそこに置く。
