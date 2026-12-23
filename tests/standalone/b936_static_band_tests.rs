//! B-936: HTTP/2・HTTP/3 の静的配信は、本体のキャッシュに入らない 64 KiB 超〜256 KiB のファイルを、本文を返さない応答（HEAD・304・
//! 範囲・事前圧縮の兄弟）のために丸ごと読まない。
//!
//! 読んだ量は `/proc/<pid>/io` の `rchar`（read 系のシステムコールが返したバイト数）で見る。

use super::f408_h2_static_streaming_tests::*;
use super::h2_raw_client::serial;
use super::standalone::parity::*;
use super::standalone::*;

/// 1 つの場合に送る要求の数
const ROUNDS: usize = 20;
const SIZE: usize = 100 * KIB;

/// veil が read 系のシステムコールで読んだバイト数
fn read_bytes(veil: &VeilProcess) -> usize {
    let io = std::fs::read_to_string(format!("/proc/{}/io", veil.pid())).unwrap();
    let line = io.lines().find_map(|l| l.strip_prefix("rchar: "));
    line.expect("rchar").trim().parse().unwrap()
}

fn check(protos: &[Proto]) {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let data = noise(SIZE, 3);
    let br = noise(3000, 4);
    let (veil, ports) = spawn(
        dir.path(),
        &[("band.js", &data), ("sib.js", &data), ("sib.js.br", &br)],
    );
    for &proto in protos {
        // `ROUNDS` 回求めて、1 要求あたりに veil が読んだ量と、最後の応答を返す
        let ask = |method: &str, path: &str, headers: &[(&str, &str)]| {
            let before = read_bytes(&veil);
            let mut last = None;
            for _ in 0..ROUNDS {
                last = Some(fetch(proto, ports, method, path, headers, b""));
            }
            ((read_bytes(&veil) - before) / ROUNDS, last.unwrap())
        };
        let size = SIZE.to_string();
        let ae = [("accept-encoding", "br")];

        // 全部を返す応答は 1 度だけ読む（測り方が読みを捉えていることの確かめを兼ねる）
        let (read, full) = ask("GET", "/plain/band.js", &[]);
        assert_eq!(full.status, 200, "{}", veil.log());
        assert!(full.body == data);
        assert!((SIZE..SIZE * 3 / 2).contains(&read), "GET read {read}");
        let etag = full.header("etag").unwrap().to_string();
        let (read, r) = ask("GET", "/plain/band.js", &[("if-none-match", "\"x\"")]);
        assert_eq!(r.status, 200);
        assert!(r.body == data);
        assert!((SIZE..SIZE * 3 / 2).contains(&read), "no match read {read}");
        let (read, r) = ask("GET", "/pre/band.js", &ae);
        assert_eq!((r.status, r.header("content-encoding")), (200, None));
        assert_eq!(r.header("vary"), Some("Accept-Encoding"));
        assert!(r.body == data);
        assert!(
            (SIZE..SIZE * 3 / 2).contains(&read),
            "no sibling read {read}"
        );

        // 本文を返さない・一部だけ・兄弟を返す応答は、元のファイルを丸ごと読まない（読んだ量は最後にまとめて見る）
        let mut reads = Vec::new();
        let (read, r) = ask("HEAD", "/plain/band.js", &[]);
        assert_eq!((r.status, r.body.len()), (200, 0));
        assert_eq!(r.header("content-length"), Some(&*size));
        assert_eq!(r.header("etag"), Some(&*etag));
        reads.push(("HEAD", read));
        let (read, r) = ask("GET", "/plain/band.js", &[("if-none-match", &etag)]);
        assert_eq!((r.status, r.body.len()), (304, 0));
        assert_eq!(r.header("etag"), Some(&*etag));
        reads.push(("304", read));
        let (read, r) = ask("GET", "/plain/band.js", &[("range", "bytes=70000-70099")]);
        assert_eq!(r.status, 206);
        assert!(r.body == data[70_000..70_100]);
        assert_eq!(
            r.header("content-range"),
            Some(&*format!("bytes 70000-70099/{size}"))
        );
        reads.push(("a range", read));
        let (read, r) = ask("GET", "/pre/sib.js", &ae);
        assert_eq!((r.status, r.header("content-encoding")), (200, Some("br")));
        assert!(r.body == br);
        reads.push(("a sibling", read));
        reads.retain(|&(_, read)| read >= SIZE / 4);
        assert!(reads.is_empty(), "{proto:?} read the whole file: {reads:?}");
    }
}

#[test]
fn b936_h2_answers_without_the_whole_body_do_not_read_the_file() {
    check(&[Proto::H2c, Proto::H2Tls]);
}

#[cfg(feature = "http3")]
#[test]
fn b936_h3_answers_without_the_whole_body_do_not_read_the_file() {
    check(&[Proto::H3]);
}
