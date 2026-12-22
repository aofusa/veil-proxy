//! F-355 第 1 段: ディスクの層の試験（Linux）。
//!
//! 層は試験ごとに一時ディレクトリの下に作り、試験の終わりに止める（層のスレッドが fd を閉じる。1 つの試験が開いたままに
//! する fd は、ルート・錠・世代のディレクトリと書きかけの数件だけ）。

// 理由付き allow: 試験は層の外からファイルを作る・壊す・調べる（同期の FS。データプレーンの外）
#![allow(clippy::disallowed_methods)]

use super::*;
use crate::cache::key::CacheableMethod;
use crate::cache::{CacheKey, CacheManager, CacheStorage, StoreLimits};
use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::sync::atomic::AtomicBool;

/// 試験の上限（掃除・消し直しの間隔は長くして、試験が呼んだときだけ動かす）
fn limits(max: u64) -> TierLimits {
    TierLimits {
        max_bytes: max,
        threshold: 0,
        queue_max: QUEUE_MAX,
        backoff: Duration::from_secs(60),
        retry: Duration::from_secs(3600),
    }
}

/// 試験の層（落とすと止める）
struct TestTier {
    t: &'static DiskTier,
    dir: Option<tempfile::TempDir>,
}

impl TestTier {
    fn base(&self) -> &Path {
        self.dir.as_ref().unwrap().path()
    }

    fn root(&self) -> PathBuf {
        self.base().join("c")
    }

    fn gen_dir(&self) -> PathBuf {
        self.root().join(self.t.generation())
    }

    /// 止めて一時ディレクトリを返す（同じディレクトリで次の層を起こす試験）
    fn into_dir(mut self) -> tempfile::TempDir {
        assert!(self.t.stop(Instant::now() + Duration::from_secs(10)));
        self.dir.take().unwrap()
    }
}

impl std::ops::Deref for TestTier {
    type Target = DiskTier;
    fn deref(&self) -> &DiskTier {
        self.t
    }
}

impl Drop for TestTier {
    fn drop(&mut self) {
        self.t.stop(Instant::now() + Duration::from_secs(10));
    }
}

/// `dir/c` に層を作って起こす（前の世代を消し終えるまで待つ）
fn start(dir: tempfile::TempDir, l: TierLimits) -> TestTier {
    let t = match DiskTier::prepare(&dir.path().join("c"), None, l) {
        Ok(t) => Box::leak(Box::new(t)),
        Err(e) => panic!("prepare: {e}"),
    };
    t.spawn(0).unwrap();
    t.settle();
    assert!(t.is_ready());
    TestTier { t, dir: Some(dir) }
}

fn tier(max: u64) -> TestTier {
    start(tempfile::tempdir().unwrap(), limits(max))
}

/// 起こさずに準備だけした層（落とすと fd を閉じる）
fn prepared(path: &Path) -> TestTier {
    let t = match DiskTier::prepare(path, None, limits(1 << 20)) {
        Ok(t) => Box::leak(Box::new(t)),
        Err(e) => panic!("prepare: {e}"),
    };
    TestTier { t, dir: None }
}

/// 準備が断った文
fn refused(path: &Path, run_as: Option<(u32, u32)>) -> String {
    match DiskTier::prepare(path, run_as, limits(1 << 20)) {
        Ok(t) => {
            t.stop(Instant::now());
            panic!("prepare of {} was not refused", path.display())
        }
        Err(e) => e,
    }
}

fn uid_gid() -> (u32, u32) {
    // SAFETY: 引数の無い読み取りだけの呼び出し
    unsafe { (libc::geteuid(), libc::getegid()) }
}

fn mkdir(p: &Path, mode: u32) {
    fs::create_dir(p).unwrap();
    fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
}

/// 開いた fd の許可のビット（fstat）
fn mode_of(p: &Path) -> u32 {
    fs::File::open(p).unwrap().metadata().unwrap().mode() & 0o7777
}

/// 決まった中身の本文
fn body(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

/// 本文を書いて公開する（受け取る先が受け取ったものを返す）
fn put(t: &'static DiskTier, key: u64, data: &[u8], known: bool) -> Option<DiskBody> {
    let mut w = t.begin(known.then_some(data.len() as u64), key).ok()?;
    for c in data.chunks(3000) {
        w.append(Bytes::copy_from_slice(c)).ok()?;
    }
    let (tx, rx) = mpsc::channel();
    w.commit(move |b| {
        let _ = tx.send(b);
    });
    rx.recv_timeout(Duration::from_secs(30)).unwrap()
}

/// ルートの下のディレクトリでない名前の全部（ルートからの名前。錠は除く）
fn files_under(root: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        for e in fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let p = e.path();
            if e.file_type().unwrap().is_dir() {
                walk(root, &p, out);
            } else {
                out.push(p.strip_prefix(root).unwrap().display().to_string());
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.retain(|n| n != ".lock");
    out.sort();
    out
}

/// ルートの直下の名前
fn names_in(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

/// 予約とファイルの数（と書いていないバイト）
fn usage(t: &DiskTier) -> (u64, u64, u64) {
    (t.used_bytes(), t.used_files(), t.queued_bytes())
}

/// 試験の乱数（xorshift）
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

// ---------------------------------------------------------------------------
// 名前・許可
// ---------------------------------------------------------------------------

/// 名前は起動ごとの乱数の世代の下の数え上げで、キーから作らない
#[test]
fn names_are_a_counter_under_the_generation() {
    let t = tier(1 << 20);
    let a = put(t.t, 0xdead_beef_cafe_0001, &body(5000, 1), true).unwrap();
    let b = put(t.t, 0x1234, &body(5000, 2), false).unwrap();
    let gen = t.generation().to_owned();
    assert_eq!(gen.len(), GEN_LEN);
    assert!(gen.starts_with("live-") && gen[5..].bytes().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(a.name(), format!("{gen}/00/0000000000000000"));
    assert_eq!(b.name(), format!("{gen}/01/0000000000000001"));
    assert!(!a.name().contains("deadbeef") && !a.name().contains("cafe"));
    assert_eq!(fs::read(t.root().join(a.name())).unwrap(), body(5000, 1));
    let other = tier(1 << 20);
    assert_ne!(other.generation(), t.generation());
}

/// ファイルは 0600、ルート・世代・シャードのディレクトリは 0700（開いた fd の fstat で見る）
#[test]
fn files_are_0600_and_directories_0700() {
    let t = tier(1 << 20);
    let b = put(t.t, 1, &body(5000, 1), true).unwrap();
    assert_eq!(mode_of(&t.root().join(b.name())), 0o600);
    assert_eq!(mode_of(&t.root()), 0o700);
    assert_eq!(mode_of(&t.root().join(".lock")), 0o600);
    assert_eq!(mode_of(&t.gen_dir()), 0o700);
    let shards = names_in(&t.gen_dir());
    assert_eq!(shards.len(), 256);
    for s in shards {
        assert_eq!(mode_of(&t.gen_dir().join(&s)), 0o700, "{s}");
    }
    // 書きかけも 0600
    let mut w = t.t.begin(Some(10_000), 2).unwrap();
    w.append(Bytes::from(body(4000, 2))).unwrap();
    t.flush(false);
    let temp = t.gen_dir().join(format!("01/.w-{:016x}", w.id()));
    assert_eq!(mode_of(&temp), 0o600);
}

// ---------------------------------------------------------------------------
// 準備の検査
// ---------------------------------------------------------------------------

/// 無いディレクトリは最後の段だけ 0700 で作り、錠のファイルを 0600 で作る
#[test]
fn prepare_creates_the_directory_and_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("c");
    let t = prepared(&root);
    assert_eq!(mode_of(&root), 0o700);
    let lock = fs::symlink_metadata(root.join(".lock")).unwrap();
    assert!(lock.file_type().is_file());
    assert_eq!(lock.mode() & 0o7777, 0o600);
    assert_eq!(lock.uid(), uid_gid().0);
    // 親は作らない
    let deep = dir.path().join("a/b");
    let e = refused(&deep, None);
    assert!(e.contains("cannot resolve the parent"), "{e}");
    drop(t);
}

#[test]
fn prepare_refuses_a_symbolic_link() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    mkdir(&real, 0o700);
    let link = dir.path().join("c");
    symlink(&real, &link).unwrap();
    for path in [link.clone(), dir.path().join("c/")] {
        let e = refused(&path, None);
        assert_eq!(
            e,
            format!(
                "[route.cache] disk_path \"{}\": is a symbolic link; set disk_path to the directory itself",
                link.display()
            )
        );
    }
    // リンクの先には何も作らない
    assert!(names_in(&real).is_empty());
}

#[test]
fn prepare_refuses_a_mode_open_to_others() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("c");
    mkdir(&root, 0o750);
    let e = refused(&root, None);
    assert_eq!(
        e,
        format!(
            "[route.cache] disk_path \"{}\": mode 0750 lets other users read cached responses; use 0700",
            root.display()
        )
    );
    fs::set_permissions(&root, fs::Permissions::from_mode(0o701)).unwrap();
    assert!(refused(&root, None).contains("mode 0701 lets other users"));
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    drop(prepared(&root));
}

#[test]
fn prepare_refuses_a_directory_of_another_user() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("c");
    mkdir(&root, 0o700);
    let (uid, gid) = uid_gid();
    let e = refused(&root, Some((uid + 1, gid)));
    assert_eq!(
        e,
        format!(
            "[route.cache] disk_path \"{}\": the directory is owned by uid {uid} but veil runs as uid {}; change its \
             owner or remove it so that veil creates it",
            root.display(),
            uid + 1
        )
    );
}

#[test]
fn prepare_refuses_a_parent_writable_by_others() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("p");
    mkdir(&parent, 0o770);
    let root = parent.join("c");
    let want = format!(
        "[route.cache] disk_path \"{}\": the parent \"{}\" is writable by other users",
        root.display(),
        parent.display()
    );
    // 無いディレクトリは作る前に、あるディレクトリは自分の検査の後に断る
    assert_eq!(refused(&root, None), want);
    assert!(!root.exists());
    mkdir(&root, 0o700);
    assert_eq!(refused(&root, None), want);
    // スティッキーのディレクトリ（/tmp の形）は入れ替えられないので通す
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o1777)).unwrap();
    drop(prepared(&root));
}

/// 親が root でも実行の利用者でもない利用者の持ち物（その利用者がディレクトリを入れ替えられる）
#[test]
fn prepare_refuses_a_parent_of_another_user() {
    let (uid, gid) = uid_gid();
    if uid == 0 {
        // root では試験の一時ディレクトリが root の持ち物になり、ほかの利用者の親を作れない
        eprintln!("F-355: not exercised as root");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("c");
    let e = refused(&root, Some((uid + 1, gid)));
    assert!(
        e.contains(&format!(
            "the parent \"{}\" is owned by uid {uid}, who could replace the directory",
            fs::canonicalize(dir.path()).unwrap().display()
        )),
        "{e}"
    );
    assert!(!root.exists());
}

#[test]
fn prepare_refuses_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("c");
    fs::write(&root, b"x").unwrap();
    assert_eq!(
        refused(&root, None),
        format!(
            "[route.cache] disk_path \"{}\": is not a directory",
            root.display()
        )
    );
}

/// 錠の名前のリンクは辿らない（リンクの先を作らない）
#[test]
fn prepare_refuses_a_linked_lock_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("c");
    mkdir(&root, 0o700);
    let target = dir.path().join("created-by-veil");
    symlink(&target, root.join(".lock")).unwrap();
    let e = refused(&root, None);
    assert!(e.contains("cannot open the lock file"), "{e}");
    assert!(!target.exists());
}

/// 1 つのディレクトリに層は 1 つ（2 つ目は錠で断る。1 つ目を止めれば錠は空く）
#[test]
fn a_second_tier_on_the_directory_is_refused_by_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("c");
    let first = prepared(&root);
    assert_eq!(
        refused(&root, None),
        format!(
            "[route.cache] disk_path \"{}\": already in use by another veil process (lock on \"{}\")",
            root.display(),
            root.join(".lock").display()
        )
    );
    drop(first);
    let again = prepared(&root);
    drop(again);
}

// ---------------------------------------------------------------------------
// 起動の掃除
// ---------------------------------------------------------------------------

/// 起動は前の世代・書きかけ・ほかの名前を消してから使えるようになる（リンクは辿らない）
#[test]
fn start_deletes_earlier_generations_and_leftovers() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("c");
    mkdir(&root, 0o700);
    let old = root.join("live-00000000000000ab");
    mkdir(&old, 0o700);
    mkdir(&old.join("00"), 0o700);
    mkdir(&old.join("01"), 0o700);
    fs::write(old.join("00/0000000000000001"), body(5000, 1)).unwrap();
    fs::write(old.join("01/.w-0000000000000002"), body(100, 2)).unwrap();
    fs::write(root.join("stray"), b"x").unwrap();
    fs::create_dir_all(root.join("straydir/a")).unwrap();
    fs::write(root.join("straydir/a/f"), b"y").unwrap();
    let outside = dir.path().join("outside");
    mkdir(&outside, 0o700);
    fs::write(outside.join("keep"), b"k").unwrap();
    symlink(&outside, root.join("link")).unwrap();
    let t = start(dir, limits(1 << 20));
    assert_eq!(
        names_in(&t.root()),
        vec![".lock".to_owned(), t.generation().to_owned()]
    );
    assert!(files_under(&t.root()).is_empty());
    assert_eq!(fs::read(t.base().join("outside/keep")).unwrap(), b"k");
    assert_eq!(usage(&t), (0, 0, 0));
    assert_eq!(t.errors(Op::DeleteOld), 0);
}

/// 消せなかった前の世代の残りは数え（上限から引かれる）、消せるようになったら消して返す
#[test]
fn start_charges_what_it_cannot_delete_and_retries() {
    if uid_gid().0 == 0 {
        eprintln!("F-355: not exercised as root");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("c");
    mkdir(&root, 0o700);
    let old = root.join("live-00000000000000ab");
    mkdir(&old, 0o700);
    let shard = old.join("00");
    mkdir(&shard, 0o700);
    fs::write(shard.join("0000000000000001"), body(10_000, 1)).unwrap();
    // 書けないシャード（中のファイルを消せない）
    fs::set_permissions(&shard, fs::Permissions::from_mode(0o500)).unwrap();
    let t = start(dir, limits(1 << 20));
    assert_eq!(usage(&t), (12_288, 1, 0));
    assert_eq!(t.orphan_bytes(), 12_288);
    assert_eq!(t.errors(Op::DeleteOld), 1);
    assert!(shard.join("0000000000000001").exists());
    fs::set_permissions(&shard, fs::Permissions::from_mode(0o700)).unwrap();
    t.flush(true);
    assert_eq!(usage(&t), (0, 0, 0));
    assert_eq!(t.orphan_bytes(), 0);
    assert!(!old.exists());
}

/// ルートを調べられないうちは使えるようにしない（数えていない前の世代の上に、新しい保存を重ねない）。調べられたら
/// 消してから使えるようにする
#[test]
fn start_is_not_ready_until_the_directory_was_listed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("c");
    mkdir(&root, 0o700);
    fs::write(root.join("stray"), b"x").unwrap();
    let mut t = prepared(&root);
    t.dir = Some(dir);
    t.inject(INJECT_DELETE_OLD);
    t.t.spawn(0).unwrap();
    t.settle();
    assert!(!t.is_ready());
    assert_eq!(t.t.begin(Some(1), 1).err(), Some(Skip::NotReady));
    assert_eq!(t.errors(Op::DeleteOld), 1);
    assert!(root.join("stray").exists());
    t.flush(true);
    assert!(t.is_ready());
    assert!(files_under(&root).is_empty());
    assert!(put(t.t, 1, &body(10, 1), true).is_some());
}

// ---------------------------------------------------------------------------
// 予約
// ---------------------------------------------------------------------------

/// 多くのスレッドが同時に予約・書き込み・公開・やめる・落とす・書き込みの失敗を重ねても、予約の数は上限を一度も超えず
/// （見張りのスレッドがずっと見る）、全部を落とせば 0 に戻り、ファイルも残らない
// Reserve の断りの断言は複数のスレッドの予約が同時に残ることに（1 本ずつ順に走ると上限にまず届かない）、samples は見張りが CPU を貰えることに依る
#[test]
fn concurrent_reservations_stay_within_the_limits_and_return_to_zero() {
    let max = 1 << 20;
    let mut l = limits(max);
    l.backoff = Duration::ZERO;
    let t = start(tempfile::tempdir().unwrap(), l);
    let tier = t.t;
    let done = Arc::new(AtomicBool::new(false));
    let watcher = {
        let done = Arc::clone(&done);
        std::thread::spawn(move || {
            let (mut bytes, mut files, mut samples) = (0u64, 0u64, 0u64);
            while !done.load(Ordering::Relaxed) {
                bytes = bytes.max(tier.used_bytes());
                files = files.max(tier.used_files());
                samples += 1;
                std::hint::spin_loop();
            }
            (bytes, files, samples)
        })
    };
    let workers: Vec<_> = (0..8u64)
        .map(|w| {
            std::thread::spawn(move || {
                let mut rng =
                    Rng(0x2545_f491_4f6c_dd1d ^ (w + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15));
                let mut kept: Vec<DiskBody> = Vec::new();
                let (mut published, mut refused) = (0u32, 0u32);
                for i in 0..150u64 {
                    let n = 1 + (rng.next() % 150_000) as usize;
                    let data = body(n, (w ^ i) as u8);
                    let known = rng.next().is_multiple_of(2);
                    let Ok(mut wr) = tier.begin(known.then_some(n as u64), rng.next() % 32) else {
                        refused += 1;
                        continue;
                    };
                    if rng.next().is_multiple_of(16) {
                        tier.inject(INJECT_WRITE);
                    }
                    let step = 1 + (rng.next() % 40_000) as usize;
                    let complete = data
                        .chunks(step)
                        .all(|c| wr.append(Bytes::copy_from_slice(c)).is_ok());
                    if !complete || rng.next().is_multiple_of(8) {
                        drop(wr);
                    } else {
                        let (tx, rx) = mpsc::channel();
                        wr.commit(move |b| {
                            let _ = tx.send(b);
                        });
                        if let Some(b) = rx.recv_timeout(Duration::from_secs(30)).unwrap() {
                            assert_eq!(b.len(), n as u64);
                            assert_eq!(b.read_all().unwrap(), data);
                            published += 1;
                            kept.push(b);
                        }
                    }
                    if !kept.is_empty() && (kept.len() > 4 || rng.next().is_multiple_of(3)) {
                        let at = (rng.next() % kept.len() as u64) as usize;
                        kept.swap_remove(at);
                    }
                }
                (published, refused)
            })
        })
        .collect();
    let (mut published, mut refused) = (0, 0);
    for w in workers {
        let (p, r) = w.join().unwrap();
        published += p;
        refused += r;
    }
    t.settle();
    done.store(true, Ordering::Relaxed);
    let (peak_bytes, peak_files, samples) = watcher.join().unwrap();
    assert!(peak_bytes <= max, "peak {peak_bytes} > {max}");
    assert!(peak_files <= max / PAGE, "peak files {peak_files}");
    assert!(samples > 1000, "{samples}");
    // 上限・同じキー・大きすぎる本文で断った書き込みも、公開した書き込みも十分にあった
    assert!(
        published > 100 && refused > 10,
        "published {published} refused {refused}"
    );
    assert!(t.skipped(Skip::Reserve) > 0 && t.skipped(Skip::TooLarge) > 0);
    assert_eq!(usage(&t), (0, 0, 0));
    assert!(files_under(&t.root()).is_empty());
}

/// 断られる予約は、数を一瞬も動かさない（足してから戻す形だと、その間の数が上限を超え、ほかの予約も断られる）。窓は
/// 数 ns なので、断られるだけの予約を多くのスレッドで回し続け、どのスレッドからも動いて見えないことを確かめる
#[test]
fn a_refused_reservation_never_moves_the_count() {
    let total = AtomicU64::new(90);
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                for _ in 0..200_000 {
                    assert!(!reserve(&total, 20, 100));
                    assert_eq!(total.load(Ordering::Relaxed), 90);
                }
            });
        }
    });
    assert!(reserve(&total, 10, 100));
    assert_eq!(total.load(Ordering::Relaxed), 100);
}

/// 競い合う予約（2 つは入らない大きさ）でも、数は上限を一瞬も超えない（先に読んで確かめ、足してから戻す形は、同じ値を
/// 読んだ 2 本が両方足す。各スレッドが自分の予約の直後に数を見る）
#[test]
fn racing_reservations_never_pass_the_limit() {
    let total = AtomicU64::new(0);
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                for _ in 0..200_000 {
                    let reserved = reserve(&total, 60, 100);
                    let seen = total.load(Ordering::Relaxed);
                    assert!(seen <= 100, "{seen}");
                    if reserved {
                        total.fetch_sub(60, Ordering::Relaxed);
                    }
                }
            });
        }
    });
    assert_eq!(total.load(Ordering::Relaxed), 0);
}

/// 上限に入らない予約は何も残さない（先に取ったファイルの数も戻す）
#[test]
fn refused_reservations_roll_back() {
    // 64 KiB: ファイル 16・1 エントリ 8 KiB
    let t = tier(16 * PAGE);
    let kept: Vec<DiskBody> = (0..8)
        .map(|k| put(t.t, k, &body(8000, k as u8), true).unwrap())
        .collect();
    assert_eq!(usage(&t), (16 * PAGE, 8, 0));
    assert_eq!(t.t.begin(Some(1), 100).err(), Some(Skip::Reserve));
    assert_eq!(usage(&t), (16 * PAGE, 8, 0));
    assert_eq!(t.take_need(), PAGE);
    // 長さの分からない本文は書くときに予約する
    let mut w = t.t.begin(None, 101).unwrap();
    assert_eq!(usage(&t), (16 * PAGE, 9, 0));
    assert_eq!(w.append(Bytes::from_static(b"x")), Err(Skip::Reserve));
    drop(w);
    t.settle();
    assert_eq!(usage(&t), (16 * PAGE, 8, 0));
    assert_eq!(t.skipped(Skip::Reserve), 2);
    // 同じキーは書き終えていれば再び書ける（予約の失敗で同じキーの印を残さない）
    drop(kept);
    t.settle();
    assert_eq!(usage(&t), (0, 0, 0));
    assert!(put(t.t, 100, &body(10, 1), true).is_some());
}

/// やめた書き込みは書きかけを消して予約を全部返す
#[test]
fn abort_releases_the_reservation_and_deletes_the_temp() {
    let t = tier(1 << 20);
    let mut w = t.t.begin(Some(10_000), 1).unwrap();
    w.append(Bytes::from(body(6000, 1))).unwrap();
    t.flush(false);
    let gen = t.generation().to_owned();
    assert_eq!(
        files_under(&t.root()),
        vec![format!("{gen}/00/.w-0000000000000000")]
    );
    assert_eq!(usage(&t), (12_288, 1, 0));
    drop(w);
    t.settle();
    assert_eq!(usage(&t), (0, 0, 0));
    assert!(files_under(&t.root()).is_empty());
    assert!(t.t.begin(Some(1), 1).is_ok());
}

/// 作る・書く・名前を変えるのに失敗した書き込みは公開せず、予約を全部返し、ファイルを残さず、しばらくディスクを使わない
#[test]
fn failed_writes_release_everything_and_back_off() {
    for (bit, op) in [
        (INJECT_CREATE, Op::Write),
        (INJECT_WRITE, Op::Write),
        (INJECT_RENAME, Op::Rename),
    ] {
        let t = tier(1 << 20);
        t.inject(bit);
        assert!(put(t.t, 7, &body(5000, 1), true).is_none(), "{op:?}");
        t.settle();
        assert_eq!(usage(&t), (0, 0, 0), "{op:?}");
        assert!(files_under(&t.root()).is_empty(), "{op:?}");
        assert_eq!(t.errors(op), 1, "{op:?}");
        assert!(!t.is_ready());
        assert_eq!(t.t.begin(Some(1), 8).err(), Some(Skip::Backoff));
        assert_eq!(t.skipped(Skip::Backoff), 1);
    }
}

/// 消せなかったファイルは数えたまま残し、消し直して消せたら返す
#[test]
fn a_failed_unlink_stays_charged_until_retried() {
    let t = tier(1 << 20);
    let b = put(t.t, 1, &body(5000, 3), true).unwrap();
    let path = t.root().join(b.name());
    assert_eq!((b.len(), b.charge()), (5000, 8192));
    assert_eq!(usage(&t), (8192, 1, 0));
    t.inject(INJECT_UNLINK);
    drop(b);
    t.settle();
    assert_eq!(usage(&t), (8192, 1, 0));
    assert!(path.exists());
    assert_eq!(t.errors(Op::Unlink), 1);
    t.flush(true);
    assert_eq!(usage(&t), (0, 0, 0));
    assert!(!path.exists());
}

/// 書き込みに失敗した書きかけを消せなければ、書こうとした分まで数えたまま残す（途中まで書いて失敗したファイルの
/// 大きさは分からない。少なく数えると、実際の大きさが上限を超え得る）
#[test]
fn a_failed_write_that_cannot_be_deleted_stays_charged() {
    if uid_gid().0 == 0 {
        eprintln!("F-355: not exercised as root");
        return;
    }
    let t = tier(1 << 20);
    let mut w = t.t.begin(Some(100_000), 1).unwrap();
    w.append(Bytes::from(body(5000, 1))).unwrap();
    t.flush(false);
    // 書けないシャード（名前を消せない。開いてある書きかけには書ける）
    let shard = t.gen_dir().join("00");
    fs::set_permissions(&shard, fs::Permissions::from_mode(0o500)).unwrap();
    t.inject(INJECT_WRITE);
    w.append(Bytes::from(body(10_000, 2))).unwrap();
    let (tx, rx) = mpsc::channel();
    w.commit(move |b| {
        let _ = tx.send(b.is_some());
    });
    assert!(!rx.recv_timeout(Duration::from_secs(30)).unwrap());
    t.settle();
    assert_eq!(usage(&t), (16_384, 1, 0));
    assert_eq!(t.errors(Op::Unlink), 1);
    fs::set_permissions(&shard, fs::Permissions::from_mode(0o700)).unwrap();
    t.flush(true);
    assert_eq!(usage(&t), (0, 0, 0));
    assert!(files_under(&t.root()).is_empty());
}

/// 消し直しは、新しい仕事が来なくても間隔ごとに走る
#[test]
fn unlink_is_retried_without_new_jobs() {
    let mut l = limits(1 << 20);
    l.retry = Duration::from_millis(20);
    let t = start(tempfile::tempdir().unwrap(), l);
    let b = put(t.t, 1, &body(5000, 3), true).unwrap();
    let path = t.root().join(b.name());
    t.inject(INJECT_UNLINK);
    drop(b);
    let deadline = Instant::now() + Duration::from_secs(10);
    while t.used_files() != 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(usage(&t), (0, 0, 0));
    assert!(!path.exists());
    assert_eq!(t.errors(Op::Unlink), 1);
}

// ---------------------------------------------------------------------------
// 公開・同一性
// ---------------------------------------------------------------------------

/// 書いている間は書きかけの名前だけがあり、受け取る先へ渡るときには本文の全部が公開の名前にある
#[test]
fn no_partial_file_is_ever_visible() {
    let t = tier(1 << 20);
    let data = body(20_000, 9);
    let mut w = t.t.begin(Some(20_000), 1).unwrap();
    let id = w.id();
    w.append(Bytes::copy_from_slice(&data[..12_000])).unwrap();
    t.flush(false);
    let shard = t.gen_dir().join(format!("{:02x}", id as u8));
    let temp = shard.join(format!(".w-{id:016x}"));
    let fin = shard.join(format!("{id:016x}"));
    assert!(temp.exists() && !fin.exists());
    assert_eq!(fs::metadata(&temp).unwrap().len(), 12_000);
    w.append(Bytes::copy_from_slice(&data[12_000..])).unwrap();
    let (tx, rx) = mpsc::channel();
    let (fin2, temp2, data2) = (fin.clone(), temp.clone(), data.clone());
    w.commit(move |b| {
        let seen = (
            b.is_some(),
            fin2.exists(),
            temp2.exists(),
            fs::read(&fin2).ok() == Some(data2),
        );
        let _ = tx.send((seen, b));
    });
    let (seen, b) = rx.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(seen, (true, true, false, true));
    assert_eq!(b.unwrap().read_all().unwrap(), data);
}

/// 書いた長さが `Content-Length` と違う・空の本文は公開しない
#[test]
fn a_wrong_length_is_not_published() {
    let t = tier(1 << 20);
    let mut w = t.t.begin(Some(10_000), 1).unwrap();
    w.append(Bytes::from(body(6000, 1))).unwrap();
    let (tx, rx) = mpsc::channel();
    w.commit(move |b| {
        let _ = tx.send(b.is_some());
    });
    assert!(!rx.recv_timeout(Duration::from_secs(30)).unwrap());
    let w = t.t.begin(None, 2).unwrap();
    let (tx, rx) = mpsc::channel();
    w.commit(move |b| {
        let _ = tx.send(b.is_some());
    });
    assert!(!rx.recv_timeout(Duration::from_secs(30)).unwrap());
    // 長さを超えて渡そうとすると断る
    let mut w = t.t.begin(Some(10), 3).unwrap();
    assert_eq!(w.append(Bytes::from(body(11, 1))), Err(Skip::TooLarge));
    drop(w);
    t.settle();
    assert_eq!(usage(&t), (0, 0, 0));
    assert!(files_under(&t.root()).is_empty());
}

/// 途中を渡せなかった本文は、呼び出し側が続きを渡して終えても公開しない（長さの分からない本文は、渡した分の合計が
/// 書いた長さと合うので、長さの検査だけでは抜けに気付けない）
#[test]
fn a_body_with_a_refused_chunk_is_never_published() {
    let mut l = limits(1 << 20);
    l.queue_max = 8192;
    let t = start(tempfile::tempdir().unwrap(), l);
    let mut w = t.t.begin(None, 1).unwrap();
    w.append(Bytes::from(body(100, 1))).unwrap();
    assert_eq!(w.append(Bytes::from(body(9000, 2))), Err(Skip::Busy));
    // 同じ理由を返し続け、数えるのは 1 回だけ
    assert_eq!(w.append(Bytes::from(body(100, 3))), Err(Skip::Busy));
    assert_eq!((w.sent(), t.skipped(Skip::Busy)), (100, 1));
    let (tx, rx) = mpsc::channel();
    w.commit(move |b| {
        let _ = tx.send(b.is_some());
    });
    assert!(!rx.recv_timeout(Duration::from_secs(30)).unwrap());
    t.settle();
    assert_eq!(usage(&t), (0, 0, 0));
    assert!(files_under(&t.root()).is_empty());
}

/// 書きかけの名前に既にあるもの（ファイル・リンク）には書かない（`O_EXCL`。`O_NOFOLLOW` だけではファイルを防げない）
#[test]
fn create_never_writes_through_a_planted_name() {
    let mut l = limits(1 << 20);
    l.backoff = Duration::ZERO;
    let t = start(tempfile::tempdir().unwrap(), l);
    let outside = t.base().join("outside");
    fs::write(&outside, b"keep").unwrap();
    symlink(&outside, t.gen_dir().join("00/.w-0000000000000000")).unwrap();
    let planted = t.gen_dir().join("01/.w-0000000000000001");
    fs::write(&planted, b"planted").unwrap();
    for key in [1, 2] {
        assert!(put(t.t, key, &body(5000, 1), true).is_none(), "{key}");
    }
    assert_eq!(fs::read(&outside).unwrap(), b"keep");
    assert_eq!(fs::read(&planted).unwrap(), b"planted");
    assert_eq!(t.errors(Op::Write), 2);
    t.settle();
    assert_eq!(usage(&t), (0, 0, 0));
    // 置かれた名前は層のものではないので消さない（止めるときに世代ごと消す）
    assert!(planted.exists());
}

/// 切り詰められたファイルは開かない
#[test]
fn open_refuses_a_truncated_file() {
    let t = tier(1 << 20);
    let b = put(t.t, 1, &body(20_000, 1), true).unwrap();
    let p = t.root().join(b.name());
    fs::OpenOptions::new()
        .write(true)
        .open(&p)
        .unwrap()
        .set_len(10_000)
        .unwrap();
    assert_eq!(b.open().unwrap_err().kind(), io::ErrorKind::InvalidData);
    assert!(b.read_all().is_err());
}

/// 差し替えられた（同じ長さのほかのファイルを名前の上へ移した）・ほかの者が置いた（同じ中身で作り直した）ファイルは
/// 開かない。どちらも落とせば名前を消して予約を返す
#[test]
fn open_refuses_a_replaced_or_foreign_file() {
    let t = tier(1 << 20);
    let b1 = put(t.t, 1, &body(20_000, 1), true).unwrap();
    let b2 = put(t.t, 2, &body(20_000, 2), true).unwrap();
    assert_eq!(b1.read_all().unwrap(), body(20_000, 1));
    let p1 = t.root().join(b1.name());
    let other = t.base().join("other");
    fs::write(&other, body(20_000, 7)).unwrap();
    fs::rename(&other, &p1).unwrap();
    assert_eq!(b1.open().unwrap_err().kind(), io::ErrorKind::InvalidData);
    // 元のファイルを残したまま（inode の番号を使い回させない）、同じ中身のファイルを同じ名前に作る
    let p2 = t.root().join(b2.name());
    let content = fs::read(&p2).unwrap();
    fs::rename(&p2, t.base().join("aside")).unwrap();
    fs::write(&p2, &content).unwrap();
    assert_eq!(b2.open().unwrap_err().kind(), io::ErrorKind::InvalidData);
    drop((b1, b2));
    t.settle();
    assert_eq!(usage(&t), (0, 0, 0));
    assert!(files_under(&t.root()).is_empty());
}

/// 名前の上のリンクは、先が層のルートの中の同じファイル（同じ inode・長さ）でも辿らない（ルートの外を指すリンクは
/// `RESOLVE_BENEATH` も断るので、ルートの中を指す相対のリンクで `RESOLVE_NO_SYMLINKS` を見る）
#[test]
fn open_refuses_a_symbolic_link() {
    let t = tier(1 << 20);
    let b = put(t.t, 1, &body(20_000, 1), true).unwrap();
    let p = t.root().join(b.name());
    fs::rename(&p, t.root().join("moved")).unwrap();
    symlink("../../moved", &p).unwrap();
    assert_eq!(fs::read(&p).unwrap(), body(20_000, 1));
    let e = b.open().unwrap_err();
    assert_eq!(e.raw_os_error(), Some(libc::ELOOP), "{e:?}");
}

// ---------------------------------------------------------------------------
// 断る理由
// ---------------------------------------------------------------------------

#[test]
fn single_flight_and_skip_reasons() {
    let mut l = limits(1 << 20);
    l.queue_max = 8192;
    let t = start(tempfile::tempdir().unwrap(), l);
    let w1 = t.t.begin(Some(100), 5).unwrap();
    assert_eq!(t.t.begin(Some(100), 5).err(), Some(Skip::InFlight));
    drop(w1);
    t.settle();
    drop(t.t.begin(Some(100), 5).unwrap());
    assert_eq!(
        t.t.begin(Some((1 << 20) / 8 + 1), 6).err(),
        Some(Skip::TooLarge)
    );
    let mut w = t.t.begin(None, 6).unwrap();
    assert_eq!(
        w.append(Bytes::from(vec![0u8; (1 << 20) / 8 + 1])),
        Err(Skip::TooLarge)
    );
    drop(w);
    let mut w = t.t.begin(None, 7).unwrap();
    assert_eq!(w.append(Bytes::from(vec![0u8; 9000])), Err(Skip::Busy));
    assert_eq!(w.sent(), 0);
    drop(w);
    assert_eq!(t.skipped(Skip::InFlight), 1);
    assert_eq!(t.skipped(Skip::TooLarge), 2);
    assert_eq!(t.skipped(Skip::Busy), 1);
    t.settle();
    assert_eq!(usage(&t), (0, 0, 0));
    // 起こしていない層（前の世代を消す前）は使えない
    let dir = tempfile::tempdir().unwrap();
    let unstarted = prepared(&dir.path().join("c"));
    assert!(!unstarted.is_ready());
    assert_eq!(unstarted.t.begin(Some(1), 1).err(), Some(Skip::NotReady));
}

/// 数える理由と操作のラベル（設計で決めたメトリクスのラベル。第 4 段で出す）と、層に渡した設定
#[test]
fn labels_and_settings() {
    let skips = [
        (Skip::NotReady, "not_ready"),
        (Skip::Backoff, "backoff"),
        (Skip::Busy, "busy"),
        (Skip::InFlight, "in_flight"),
        (Skip::Reserve, "reserve"),
        (Skip::TooLarge, "too_large"),
    ];
    let ops = [
        (Op::Open, "open"),
        (Op::Read, "read"),
        (Op::Write, "write"),
        (Op::Rename, "rename"),
        (Op::Unlink, "unlink"),
        (Op::DeleteOld, "delete_old"),
    ];
    assert_eq!((skips.len(), ops.len()), (Skip::COUNT, Op::COUNT));
    let dir = tempfile::tempdir().unwrap();
    // 末尾の `/` と途中の `.` は除く
    let given = dir.path().join("./c/");
    let l = TierLimits::new(1 << 20, 65_536);
    assert_eq!(
        (l.queue_max, l.backoff, l.retry),
        (QUEUE_MAX, BACKOFF, RETRY)
    );
    let t = match DiskTier::prepare(&given, None, l) {
        Ok(t) => t,
        Err(e) => panic!("prepare: {e}"),
    };
    assert_eq!(t.path(), dir.path().join("c"));
    assert_eq!((t.max_bytes(), t.threshold()), (1 << 20, 65_536));
    for (i, (s, label)) in skips.into_iter().enumerate() {
        assert_eq!((s as usize, s.label(), t.skipped(s)), (i, label, 0));
    }
    for (i, (op, label)) in ops.into_iter().enumerate() {
        assert_eq!((op as usize, op.label(), t.errors(op)), (i, label, 0));
    }
    assert!(t.stop(Instant::now()));
}

// ---------------------------------------------------------------------------
// ストアのエントリとしての寿命
// ---------------------------------------------------------------------------

fn disk_entry(b: DiskBody, max_age: u64) -> CacheEntry {
    CacheEntry::new(200, Vec::new(), CacheStorage::Disk(Arc::new(b)), max_age)
}

fn key(path: &str) -> CacheKey {
    CacheKey::new(CacheableMethod::Get, "example.com", path, None)
}

/// ストアのどの消え方（置き換え・期限切れ・上限での追い出し・PURGE・取り直し・ストアの破棄）でも、最後の参照が
/// 落ちたところでファイルを消して予約を返す（当たりが持っている間は消えない）
#[test]
fn every_store_lifecycle_path_releases_the_file() {
    let t = tier(1 << 20);
    let put5 = |k: u64| put(t.t, k, &body(5000, k as u8), true).unwrap();
    let check = |entries: usize| {
        t.settle();
        assert_eq!(usage(&t), (entries as u64 * 8192, entries as u64, 0));
        assert_eq!(files_under(&t.root()).len(), entries);
    };
    let store = Arc::new(CacheManager::new(StoreLimits {
        max_memory_size: 1 << 20,
    }));
    // 置き換え
    let first = put5(1);
    let first_path = t.root().join(first.name());
    assert!(store.admit_for_test(key("/a"), disk_entry(first, 60)));
    assert!(store.admit_for_test(key("/a"), disk_entry(put5(2), 60)));
    check(1);
    assert!(!first_path.exists());
    // 当たりは本文を読める。当たりが持っている間は PURGE しても消えない
    let hit = store.get(&key("/a")).unwrap();
    assert_eq!(hit.disk_body().unwrap().read_all().unwrap(), body(5000, 2));
    assert!(store.purge_exact(&key("/a")));
    check(1);
    assert_eq!(hit.disk_body().unwrap().read_all().unwrap(), body(5000, 2));
    drop(hit);
    check(0);
    // 期限切れ
    assert!(store.admit_for_test(key("/old"), disk_entry(put5(3), 0)));
    assert!(store.admit_for_test(key("/new"), disk_entry(put5(4), 60)));
    check(2);
    assert_eq!(store.evict_expired(), 1);
    check(1);
    // 取り直し（当たりの本文を読めなかったとき）
    store.invalidate(&key("/new"));
    check(0);
    // 前方一致・全部の PURGE
    for (i, p) in ["/p/1", "/p/2", "/q"].iter().enumerate() {
        assert!(store.admit_for_test(key(p), disk_entry(put5(10 + i as u64), 60)));
    }
    check(3);
    assert_eq!(store.purge_by_prefix("/p/"), 2);
    check(1);
    assert_eq!(store.purge_all(), 1);
    check(0);
    // 上限での追い出し: 入らなくなるまで入れ、断られた分（入れられなかったエントリはその場で落ちる）を空ける
    let small = CacheManager::new(StoreLimits {
        max_memory_size: 2000,
    });
    let mut admitted = 0;
    for k in 0..20 {
        if !small.admit_for_test(key(&format!("/s/{k}")), disk_entry(put5(100 + k), 60)) {
            break;
        }
        admitted += 1;
    }
    assert!((1..20).contains(&admitted), "{admitted}");
    check(admitted);
    // 断られた置き換え: 古いエントリ（とそのファイル）はそのまま残り、断られた新しいファイルだけを消す
    let old = small.get(&key("/s/0")).unwrap();
    assert!(!small.admit_for_test(key("/s/0"), disk_entry(put5(150), 60)));
    assert!(Arc::ptr_eq(&old, &small.get(&key("/s/0")).unwrap()));
    assert_eq!(
        old.disk_body().unwrap().read_all().unwrap(),
        body(5000, 100)
    );
    drop(old);
    check(admitted);
    assert!(small.evict_lru() > 0);
    check(small.stats().entries);
    // ストアの破棄
    assert!(store.admit_for_test(key("/z"), disk_entry(put5(200), 60)));
    check(small.stats().entries + 1);
    drop(store);
    drop(small);
    check(0);
}

/// 索引から外したエントリをまとめて層のスレッドで落とす
#[test]
fn release_entries_drops_them_on_the_tier_thread() {
    let t = tier(1 << 20);
    let entries: Vec<Arc<CacheEntry>> = (0..3)
        .map(|k| Arc::new(disk_entry(put(t.t, k, &body(5000, 1), true).unwrap(), 60)))
        .collect();
    assert_eq!(usage(&t), (3 * 8192, 3, 0));
    t.release_entries(entries);
    t.settle();
    assert_eq!(usage(&t), (0, 0, 0));
    assert!(files_under(&t.root()).is_empty());
}

// ---------------------------------------------------------------------------
// 止める
// ---------------------------------------------------------------------------

/// 止めると書きかけとこの世代のファイルを消し（錠だけ残す）、使えなくなる。錠は空き、次の層を起こせる
#[test]
fn stop_deletes_this_generation() {
    let t = tier(1 << 20);
    let b = put(t.t, 1, &body(5000, 1), true).unwrap();
    let mut w = t.t.begin(Some(100_000), 9).unwrap();
    w.append(Bytes::from(body(40_000, 2))).unwrap();
    t.flush(false);
    assert!(t.stop(Instant::now() + Duration::from_secs(10)));
    assert_eq!(names_in(&t.root()), vec![".lock".to_owned()]);
    assert!(b.open().is_err());
    assert_eq!(t.t.begin(Some(1), 3).err(), Some(Skip::NotReady));
    // 止めた後に落としても何も起きない
    drop((w, b));
    let dir = t.into_dir();
    let again = start(dir, limits(1 << 20));
    assert_eq!(usage(&again), (0, 0, 0));
}

/// 期限を過ぎていれば消すのをやめて抜ける（残りは次の起動が消す）
#[test]
fn stop_keeps_to_its_deadline() {
    let t = tier(1 << 20);
    let shard = t.gen_dir().join("00");
    for i in 0..2000 {
        fs::write(shard.join(format!("planted-{i}")), b"x").unwrap();
    }
    let gen = t.generation().to_owned();
    let began = Instant::now();
    // 戻り値は問わない（高負荷では層のスレッドが猶予の間に抜けないことがある。終わったことは下の `into_dir` が確かめる）
    t.stop(Instant::now());
    // 待たずに戻る。実時計の上限は、高負荷のせいでは越えない大きさにする
    assert!(
        began.elapsed() < Duration::from_secs(60),
        "{:?}",
        began.elapsed()
    );
    let dir = t.into_dir();
    // スレッドが終わった後も、期限の後に消されたものは無い
    assert_eq!(names_in(&shard).len(), 2000);
    let next = start(dir, limits(1 << 20));
    assert!(!next.root().join(&gen).exists());
    assert_eq!(usage(&next), (0, 0, 0));
}
