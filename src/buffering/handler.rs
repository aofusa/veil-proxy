//! ディスクバッファ操作
//!
//! バッファリング時に大きいレスポンスをディスクにスピルオーバーする機能を提供します。

#[cfg(test)]
use std::path::PathBuf;
#[cfg(test)]
use xxhash_rust::xxh3::xxh3_64;

/// キーからディスクパスを生成（ディレクトリ分散）
///
/// ハッシュの上位ビットを使用して2層のディレクトリ構造を作成し、
/// ファイルシステムのディレクトリエントリ数を分散させます。
///
/// # 使用例
/// - テストコードでのパス生成
/// - バッファリング機能の拡張
/// - ディスクバッファの管理
///
/// # 注意
/// 実際のバッファリング処理では`disk_buffer`モジュールの関数を使用してください。
// 単体テストのみで使用（実装済み RFC/ユーティリティヘルパー）
#[cfg(test)]
pub fn key_to_path(base_path: &std::path::Path, key: &[u8]) -> PathBuf {
    let hash = xxh3_64(key);

    // ハッシュベースのパス生成
    let dir1 = format!("{:02x}", (hash >> 56) as u8);
    let dir2 = format!("{:02x}", (hash >> 48) as u8);
    let filename = format!("{:016x}.buf", hash);

    base_path.join(&dir1).join(&dir2).join(&filename)
}

/// ディスクバッファ操作（F-42: `runtime::offload` による完全非同期化）
///
/// ディスク I/O（create_dir_all / write / fsync / read / unlink）はブロッキング
/// システムコールのため、`runtime::offload`（専用スレッドプール + スレッドごと
/// eventfd の POLL_ADD で完了待機）でワーカースレッドへ退避し、**イベントループを
/// 決してブロックしない**（新規 io_uring オペコードは追加しない）。
///
/// F-120 Phase 4: 実装は `runtime::offload` + `std::fs` のみで OS 非依存のため、
/// 旧来の Linux 限定 cfg は撤去した（FreeBSD でもそのまま動作する。offload の通知 fd は
/// 非 Linux ではパイプへ自動的に切り替わる）。
pub mod disk_buffer {
    use std::io;
    use std::path::Path;
    use xxhash_rust::xxh3::xxh3_64;

    /// 退避するファイルのキー（プロセスで一意。B-321: 以前は時刻のナノ秒だけで、同じ刻みの 2 つの応答が
    /// 同じファイルを使い、片方の利用者へもう片方の本文を返し得た。F44・F58）
    pub fn unique_key() -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        static START: std::sync::OnceLock<u128> = std::sync::OnceLock::new();
        let start = *START.get_or_init(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        });
        format!(
            "buffer_{}_{}_{}",
            std::process::id(),
            start,
            NEXT.fetch_add(1, Ordering::Relaxed)
        )
    }

    /// 退避した本文のファイル。持ち主はこれ 1 つで、落とすとファイルを消す（B-626 の見直し: 以前はパスを持ち回り、
    /// 経路ごとに消していたので、消さずに抜ける経路〈Proxy-Wasm の応答ヘッダの段のローカル応答・stale-if-error〉で
    /// ファイルが残った）。消すのは FS のプールで、待たない（`Drop` の中でもイベントループを塞がない）
    #[derive(Debug)]
    pub struct SpillFile {
        path: std::path::PathBuf,
    }

    impl SpillFile {
        /// ファイルのパス（読むため。消すのは落とすとき）
        pub fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for SpillFile {
        fn drop(&mut self) {
            let path = std::mem::take(&mut self.path);
            // 理由付き allow: 同期 FS は offload のプールのスレッドで実行され、イベントループを塞がない。
            #[allow(clippy::disallowed_methods)]
            crate::runtime::offload::offload_detached(move || {
                let _ = std::fs::remove_file(path);
            });
        }
    }

    /// ディスクバッファへの非同期書き込み（offload 経由・イベントループ非ブロック）。書けなかったら、作りかけの
    /// ファイルを消して誤りを返す
    // 理由付き allow: 同期 FS（書けなかったファイルの削除）は offload 閉包内（専用ワーカースレッド）で実行され、
    // イベントループを塞がない。
    #[allow(clippy::disallowed_methods)]
    pub async fn write_to_disk(
        base_path: &Path,
        key: &[u8],
        data: Vec<u8>,
    ) -> io::Result<SpillFile> {
        let hash = xxh3_64(key);

        // ハッシュベースのパス生成（ディレクトリ分散）
        let dir1 = format!("{:02x}", (hash >> 56) as u8);
        let dir2 = format!("{:02x}", (hash >> 48) as u8);
        let filename = format!("{:016x}.buf", hash);

        let dir_path = base_path.join(&dir1).join(&dir2);
        let file_path = dir_path.join(&filename);

        // ブロッキング FS 操作一式をオフロードスレッドで実行
        let file_path_for_io = file_path.clone();
        crate::runtime::offload::offload(move || {
            std::fs::create_dir_all(&dir_path)?;
            use std::io::Write;
            // B-321: 既にある名前は開かない（O_EXCL。以前は切り詰めて開き、同じ名前の別の応答の本文を
            // 上書きしていた。F44・F58）。持ち主だけ読める（0600）
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
            let mut file = opts.open(&file_path_for_io)?;
            let written = file.write_all(&data).and_then(|()| file.sync_all());
            if written.is_err() {
                let _ = std::fs::remove_file(&file_path_for_io);
            }
            written
        })
        .await?;

        Ok(SpillFile { path: file_path })
    }

    /// ディスクバッファからの非同期読み込み（offload 経由・イベントループ非ブロック）
    // 理由付き allow: 同期 FS は offload 閉包内（専用ワーカースレッド）で実行され、イベントループを塞がない。
    #[allow(clippy::disallowed_methods)]
    pub async fn read_from_disk(path: &Path) -> io::Result<Vec<u8>> {
        let path = path.to_path_buf();
        crate::runtime::offload::offload(move || {
            let metadata = std::fs::metadata(&path)?;
            let size = metadata.len() as usize;

            let mut buf = Vec::with_capacity(size);
            #[allow(clippy::uninit_vec)]
            unsafe {
                buf.set_len(size);
            }

            use std::io::Read;
            let mut file = std::fs::File::open(&path)?;
            file.read_exact(&mut buf)?;

            Ok(buf)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    // ====================
    // key_to_path テスト
    // ====================

    #[test]
    fn test_key_to_path_generates_valid_path() {
        // キーからパスを生成
        let base = Path::new("/tmp/buffer");
        let key = b"test-key-12345";

        let path = key_to_path(base, key);

        // パスが正しい構造を持つことを確認
        assert!(path.starts_with(base));
        assert!(path.extension().is_some_and(|ext| ext == "buf"));
    }

    #[test]
    fn test_key_to_path_consistency() {
        // 同じキーで同じパスが生成される
        let base = Path::new("/var/cache");
        let key = b"consistent-key";

        let path1 = key_to_path(base, key);
        let path2 = key_to_path(base, key);

        assert_eq!(path1, path2);
    }

    #[test]
    fn test_key_to_path_different_keys() {
        // 異なるキーで異なるパスが生成される
        let base = Path::new("/cache");
        let key1 = b"key-alpha";
        let key2 = b"key-beta";

        let path1 = key_to_path(base, key1);
        let path2 = key_to_path(base, key2);

        assert_ne!(path1, path2);
    }

    #[test]
    fn test_key_to_path_directory_structure() {
        // 2層のディレクトリ構造を持つ
        let base = Path::new("/base");
        let key = b"test";

        let path = key_to_path(base, key);

        // base/XX/YY/HASH.buf 形式
        let components: Vec<_> = path.components().collect();
        // /base + XX + YY + filename = 少なくとも4つのコンポーネント
        assert!(components.len() >= 4);
    }

    #[test]
    fn test_key_to_path_empty_key() {
        // 空のキーでもパスが生成される
        let base = Path::new("/tmp");
        let key = b"";

        let path = key_to_path(base, key);

        assert!(path.starts_with(base));
        assert!(path.to_string_lossy().ends_with(".buf"));
    }

    #[test]
    fn test_key_to_path_long_key() {
        // 長いキーでもパスが生成される
        let base = Path::new("/tmp");
        let key = vec![b'x'; 10000];

        let path = key_to_path(base, &key);

        // ファイル名の長さが適切（ハッシュ16桁 + .buf）
        let filename = path.file_name().unwrap().to_string_lossy();
        assert_eq!(filename.len(), 20); // 16 + 4 (.buf)
    }

    #[test]
    fn test_key_to_path_hash_distribution() {
        // 異なるキーでディレクトリが分散される
        let base = Path::new("/cache");
        let mut directories = std::collections::HashSet::new();

        for i in 0..100 {
            let key = format!("key-{}", i);
            let path = key_to_path(base, key.as_bytes());

            // 親ディレクトリ（XX/YY部分）を抽出
            if let Some(parent) = path.parent() {
                directories.insert(parent.to_path_buf());
            }
        }

        // 100個のキーで複数のディレクトリに分散されることを確認
        // （ハッシュの性質上、完全にユニークではない可能性があるが、1より多いはず）
        assert!(directories.len() > 1);
    }

    // ====================
    // disk_buffer（F-42: offload 非同期化後のラウンドトリップ）
    // ====================

    /// write → read → remove のラウンドトリップ。
    /// リング無しコンテキストでは offload が同期インライン実行にフォールバックするため、
    /// 軽量 executor（block_on 相当）なしで poll できるよう単純な待機で駆動する。
    #[test]
    #[allow(clippy::disallowed_methods)] // 理由: 試験（FS のプールが消すのを待つ）
    fn test_disk_buffer_roundtrip() {
        use super::disk_buffer;

        fn block_on<F: std::future::Future>(mut fut: F) -> F::Output {
            use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
            fn noop(_: *const ()) {}
            fn clone(_: *const ()) -> RawWaker {
                RawWaker::new(std::ptr::null(), &VTABLE)
            }
            static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
            let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) };
            let mut cx = Context::from_waker(&waker);
            let mut fut = unsafe { std::pin::Pin::new_unchecked(&mut fut) };
            loop {
                match fut.as_mut().poll(&mut cx) {
                    Poll::Ready(v) => return v,
                    // リング無し環境では offload は同期実行のため Pending にならない
                    Poll::Pending => std::thread::yield_now(),
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let data = vec![0xABu8; 4096];
        let spill = block_on(disk_buffer::write_to_disk(
            dir.path(),
            b"rt-key",
            data.clone(),
        ))
        .unwrap();
        let path = spill.path().to_path_buf();
        assert!(path.exists());

        let read = block_on(disk_buffer::read_from_disk(&path)).unwrap();
        assert_eq!(read, data);

        // B-321: 同じキーでは上書きしない（既にあれば失敗）
        assert!(block_on(disk_buffer::write_to_disk(
            dir.path(),
            b"rt-key",
            vec![1u8; 8]
        ))
        .is_err());
        assert_eq!(block_on(disk_buffer::read_from_disk(&path)).unwrap(), data);

        // 落とすとファイルを消す（FS のプールで。待たないので消えるまで待つ）
        drop(spill);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while path.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!path.exists());
        // キーはプロセスで一意
        assert_ne!(disk_buffer::unique_key(), disk_buffer::unique_key());
    }
}
