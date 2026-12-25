//! プロトコル検出（F-216。Envoy の `tls_inspector`・`http_inspector`）。
//!
//! 接続の先頭を読んで TLS の ClientHello（SNI・ALPN）・HTTP/2 のプリフェース・HTTP/1.x のリクエスト行を
//! 見分ける。読んだバイトは捨てずに次の段（TLS の終端・HTTP のパーサ・L4 の転送）へそのまま渡す
//! （`MSG_PEEK` で読み直さない）。

use crate::http_utils::is_valid_header_name;
use crate::runtime::tcp::TcpStream;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Detected {
    /// TLS（ClientHello の SNI と ALPN）
    Tls {
        sni: Option<String>,
        alpn: Vec<String>,
    },
    Http1,
    H2c,
    /// どれでもない（L4 で転送する）
    Other,
    /// 何も来ないまま閉じた
    Closed,
}

impl Detected {
    pub fn is_tls(&self) -> bool {
        matches!(self, Detected::Tls { .. })
    }
}

const H2_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
/// 登録済みのメソッド（IANA の HTTP Method Registry）。HTTP かどうかは要求行の形で決め、ここに無いメソッドも HTTP になる。
/// 行の途中までしか届いていない時に、続きを待つかを決めるのに使う（自分から短い語を送って返事を待つプロトコルを待たせない）
const METHODS: &[&[u8]] = &[
    b"GET",
    b"POST",
    b"PUT",
    b"DELETE",
    b"HEAD",
    b"OPTIONS",
    b"PATCH",
    b"CONNECT",
    b"TRACE",
    b"QUERY",
    b"PROPFIND",
    b"PROPPATCH",
    b"MKCOL",
    b"COPY",
    b"MOVE",
    b"LOCK",
    b"UNLOCK",
    b"REPORT",
    b"SEARCH",
    b"ACL",
    b"BASELINE-CONTROL",
    b"BIND",
    b"CHECKIN",
    b"CHECKOUT",
    b"LABEL",
    b"LINK",
    b"MERGE",
    b"MKACTIVITY",
    b"MKCALENDAR",
    b"MKREDIRECTREF",
    b"MKWORKSPACE",
    b"ORDERPATCH",
    b"REBIND",
    b"UNBIND",
    b"UNCHECKOUT",
    b"UNLINK",
    b"UPDATE",
    b"UPDATEREDIRECTREF",
    b"VERSION-CONTROL",
];

/// 要求行の終わりを待つ長さ。これを超えても終わらない要求行は、HTTP として渡す（長すぎれば HTTP の処理が断る）
const REQUEST_LINE_WINDOW: usize = 8192;

/// 行の途中で待つ上限（検出の期限の無い受け口。最初のバイトから数える）
const PARTIAL_TIMEOUT: Duration = Duration::from_secs(30);

/// 先頭のバイト列を分類する。判定に足りなければ `None`（続きを読む）。
pub fn classify(buf: &[u8]) -> Option<Detected> {
    if buf.is_empty() {
        return None;
    }
    if buf[0] == 0x16 {
        // TLS レコード（handshake）
        return match parse_client_hello(buf) {
            Hello::Done { sni, alpn } => Some(Detected::Tls { sni, alpn }),
            Hello::NeedMore => None,
            Hello::Invalid => Some(Detected::Other),
        };
    }
    if buf[0] == b'P' {
        let n = buf.len().min(H2_PREFACE.len());
        if buf[..n] == H2_PREFACE[..n] {
            return if buf.len() >= H2_PREFACE.len() {
                Some(Detected::H2c)
            } else {
                None
            };
        }
    }
    classify_http1(buf)
}

/// 要求行の前の空行（RFC 9112 §2.2）を飛ばして、メソッド（tchar の並び）の長さと一緒に返す
fn method_len(buf: &[u8]) -> (&[u8], usize) {
    let start = buf.iter().position(|b| !matches!(b, b'\r' | b'\n'));
    let line = &buf[start.unwrap_or(buf.len())..];
    let end = line.iter().position(|&b| !is_valid_header_name(&[b]));
    (line, end.unwrap_or(line.len()))
}

/// HTTP/1.x の要求行（`メソッド SP 要求先 SP HTTP/1.x`）か。メソッドの名前には依らない
// B-1157: 名前の一覧で決めると、一覧に無いメソッドの要求が L4 の扱いになり、HTTP のルートと認可が効かない
fn classify_http1(buf: &[u8]) -> Option<Detected> {
    let (line, n) = method_len(buf);
    let method = &line[..n];
    if n == line.len() {
        let partial = n > 0 && METHODS.iter().any(|m| m.starts_with(method));
        return if partial { None } else { Some(Detected::Other) };
    }
    if n == 0 || line[n] != b' ' || !METHODS[..9].contains(&method) {
        return Some(Detected::Other);
    }
    if let Some(eol) = memchr::memchr(b'\n', line) {
        let l = &line[..eol];
        let l = l.strip_suffix(b"\r").unwrap_or(l);
        let http = l.len() >= 9 && &l[l.len() - 9..l.len() - 1] == b" HTTP/1.";
        return Some(if http {
            Detected::Http1
        } else {
            Detected::Other
        });
    }
    // 行の途中。登録の無いメソッドは、要求先の形（RFC 9112 §3.2 の `/`・`http`・`*`）に見える間だけ待つ
    let target = &line[n + 1..];
    let text = !target
        .iter()
        .any(|&b| (b < b' ' && b != b'\r') || b == 0x7f);
    let plausible = text && matches!(target.first(), None | Some(b'/' | b'*' | b'h' | b'H'));
    if !plausible && !METHODS.contains(&method) {
        return Some(Detected::Other);
    }
    if buf.len() > REQUEST_LINE_WINDOW {
        return Some(if text {
            Detected::Http1
        } else {
            Detected::Other
        });
    }
    None
}

/// 期限までに `classify` が決まらなかった先頭の分類。メソッドまで読めた要求行は HTTP とする（遅く送るだけで、HTTP のルートと
/// 認可を避けさせない）
pub(crate) fn undecided(buf: &[u8]) -> Detected {
    let (line, n) = method_len(buf);
    if n > 0 && line.get(n) == Some(&b' ') {
        Detected::Http1
    } else {
        Detected::Other
    }
}

enum Hello {
    Done {
        sni: Option<String>,
        alpn: Vec<String>,
    },
    NeedMore,
    Invalid,
}

/// TLS の ClientHello から SNI と ALPN を取り出す（複数レコードにまたがる場合は連結する）。
fn parse_client_hello(buf: &[u8]) -> Hello {
    // レコードを連結して handshake メッセージを組み立てる
    let mut hs: Vec<u8> = Vec::new();
    let mut p = 0usize;
    loop {
        if buf.len() < p + 5 {
            return Hello::NeedMore;
        }
        if buf[p] != 0x16 {
            return Hello::Invalid;
        }
        let len = u16::from_be_bytes([buf[p + 3], buf[p + 4]]) as usize;
        if buf.len() < p + 5 + len {
            // 1 つ目のレコードだけで判定できるなら途中でもよい
            if hs.is_empty() && buf.len() > p + 5 {
                let partial = &buf[p + 5..];
                if let Some(h) = try_hello(partial) {
                    return h;
                }
            }
            return Hello::NeedMore;
        }
        hs.extend_from_slice(&buf[p + 5..p + 5 + len]);
        p += 5 + len;
        if let Some(h) = try_hello(&hs) {
            return h;
        }
        if hs.len() > 64 * 1024 {
            return Hello::Invalid;
        }
    }
}

fn try_hello(hs: &[u8]) -> Option<Hello> {
    if hs.len() < 4 {
        return None;
    }
    if hs[0] != 0x01 {
        return Some(Hello::Invalid);
    }
    let len = ((hs[1] as usize) << 16) | ((hs[2] as usize) << 8) | hs[3] as usize;
    if hs.len() < 4 + len {
        return None;
    }
    let b = &hs[4..4 + len];
    let mut p = 2 + 32; // version + random
    let get = |p: usize, n: usize| -> Option<&[u8]> { b.get(p..p + n) };
    let sid = *b.get(p)? as usize;
    p += 1 + sid;
    let cs = u16::from_be_bytes(get(p, 2)?.try_into().ok()?) as usize;
    p += 2 + cs;
    let cm = *b.get(p)? as usize;
    p += 1 + cm;
    let mut sni = None;
    let mut alpn = Vec::new();
    if p + 2 <= b.len() {
        let ext_len = u16::from_be_bytes(get(p, 2)?.try_into().ok()?) as usize;
        p += 2;
        let end = (p + ext_len).min(b.len());
        while p + 4 <= end {
            let et = u16::from_be_bytes([b[p], b[p + 1]]);
            let el = u16::from_be_bytes([b[p + 2], b[p + 3]]) as usize;
            p += 4;
            let ed = b.get(p..p + el)?;
            p += el;
            match et {
                0 => {
                    // server_name: list_len(2) type(1) len(2) name
                    if ed.len() >= 5 && ed[2] == 0 {
                        let nl = u16::from_be_bytes([ed[3], ed[4]]) as usize;
                        if let Some(n) = ed.get(5..5 + nl) {
                            sni = std::str::from_utf8(n).ok().map(|s| s.to_ascii_lowercase());
                        }
                    }
                }
                16 => {
                    // ALPN: list_len(2) (len(1) proto)*
                    let mut q = 2usize;
                    while q < ed.len() {
                        let l = ed[q] as usize;
                        q += 1;
                        if let Some(proto) = ed.get(q..q + l) {
                            if let Ok(s) = std::str::from_utf8(proto) {
                                alpn.push(s.to_string());
                            }
                        }
                        q += l;
                    }
                }
                _ => {}
            }
        }
    }
    Some(Hello::Done { sni, alpn })
}

/// 接続の先頭を読み、分類と読んだバイトを返す。`timeout` は検出の全体の期限（サーバが先に話すプロトコルは何も来ないので、
/// 期限で `Other` にする）。`None` は、何も来なければ `PARTIAL_TIMEOUT` で `Closed`、来れば最初のバイトから同じ時間で決める。
// B-1159: 期限を読みごとに数えると、1 バイトずつ送る相手が接続を持ち続けられる
pub async fn sniff(stream: &TcpStream, timeout: Option<Duration>) -> (Detected, Vec<u8>) {
    let mut acc: Vec<u8> = Vec::new();
    let mut deadline = Instant::now() + timeout.unwrap_or(PARTIAL_TIMEOUT);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return (undecided(&acc), acc);
        }
        let first = acc.is_empty();
        let buf: Vec<u8> = Vec::with_capacity(4096);
        let (res, buf) = match crate::runtime::timeout(left, stream.read(buf)).await {
            Ok(r) => r,
            Err(_) if first && timeout.is_none() => return (Detected::Closed, acc),
            Err(_) => return (undecided(&acc), acc),
        };
        if first && timeout.is_none() {
            deadline = Instant::now() + PARTIAL_TIMEOUT;
        }
        match res {
            Ok(0) | Err(_) => {
                let d = if acc.is_empty() {
                    Detected::Closed
                } else {
                    classify(&acc).unwrap_or(Detected::Other)
                };
                return (d, acc);
            }
            Ok(n) => {
                acc.extend_from_slice(&buf[..n]);
                if let Some(d) = classify(&acc) {
                    return (d, acc);
                }
                if acc.len() > 64 * 1024 {
                    return (Detected::Other, acc);
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// ClientHello のレコード 1 つ（`sni` が `None` なら server_name の拡張を付けない）
    pub(crate) fn client_hello(sni: Option<&str>, alpn: &[&str]) -> Vec<u8> {
        let mut ext = Vec::new();
        if let Some(sni) = sni {
            let mut sn = vec![0u8];
            sn.extend_from_slice(&(sni.len() as u16).to_be_bytes());
            sn.extend_from_slice(sni.as_bytes());
            let mut sl = (sn.len() as u16).to_be_bytes().to_vec();
            sl.extend_from_slice(&sn);
            ext.extend_from_slice(&0u16.to_be_bytes());
            ext.extend_from_slice(&(sl.len() as u16).to_be_bytes());
            ext.extend_from_slice(&sl);
        }
        // ALPN
        let mut al = Vec::new();
        for a in alpn {
            al.push(a.len() as u8);
            al.extend_from_slice(a.as_bytes());
        }
        let mut alv = (al.len() as u16).to_be_bytes().to_vec();
        alv.extend_from_slice(&al);
        ext.extend_from_slice(&16u16.to_be_bytes());
        ext.extend_from_slice(&(alv.len() as u16).to_be_bytes());
        ext.extend_from_slice(&alv);
        let mut body = vec![3, 3];
        body.extend_from_slice(&[0u8; 32]);
        body.push(0); // session id
        body.extend_from_slice(&2u16.to_be_bytes());
        body.extend_from_slice(&[0x13, 0x01]);
        body.extend_from_slice(&[1, 0]);
        body.extend_from_slice(&(ext.len() as u16).to_be_bytes());
        body.extend_from_slice(&ext);
        let mut hs = vec![1u8];
        hs.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
        hs.extend_from_slice(&body);
        let mut rec = vec![0x16, 3, 1];
        rec.extend_from_slice(&(hs.len() as u16).to_be_bytes());
        rec.extend_from_slice(&hs);
        rec
    }

    #[test]
    fn detects_tls_with_sni_and_alpn() {
        let ch = client_hello(
            Some("outbound_.80_._.whoami.demo.svc.cluster.local"),
            &["istio-http/1.1", "istio", "http/1.1"],
        );
        let d = classify(&ch).unwrap();
        assert_eq!(
            d,
            Detected::Tls {
                sni: Some("outbound_.80_._.whoami.demo.svc.cluster.local".into()),
                alpn: vec!["istio-http/1.1".into(), "istio".into(), "http/1.1".into()]
            }
        );
        // 途中で切れていれば続きを待つ
        assert!(classify(&ch[..20]).is_none());
        // 2 つのレコードに分かれていても読める
        let hs = &ch[5..];
        let (a, b) = hs.split_at(30);
        let mut two = vec![0x16, 3, 1];
        two.extend_from_slice(&(a.len() as u16).to_be_bytes());
        two.extend_from_slice(a);
        two.extend_from_slice(&[0x16, 3, 1]);
        two.extend_from_slice(&(b.len() as u16).to_be_bytes());
        two.extend_from_slice(b);
        assert!(classify(&two).unwrap().is_tls());
    }

    #[test]
    fn detects_http() {
        assert_eq!(
            classify(b"GET / HTTP/1.1\r\nHost: a\r\n\r\n"),
            Some(Detected::Http1)
        );
        assert_eq!(classify(b"GE"), None);
        assert_eq!(classify(b"GET /"), None);
        assert_eq!(classify(H2_PREFACE), Some(Detected::H2c));
        assert_eq!(classify(b"PRI * HTT"), None);
        assert_eq!(classify(b"\x00\x01binary"), Some(Detected::Other));
        assert_eq!(classify(b"GET foo bar\r\n"), Some(Detected::Other));
    }

    /// B-1157: 要求行は、メソッドの名前でなく形で見分ける
    #[test]
    fn b1157_a_request_line_is_http_whatever_the_method() {
        for line in [
            &b"PROPFIND / HTTP/1.1\r\nhost: a\r\n\r\n"[..],
            b"VERSION-CONTROL /a HTTP/1.1\r\n",
            b"brew /pot HTTP/1.1\r\n",
            b"X!#$%&'*+-.^_`|~9 /a HTTP/1.0\r\n",
            b"M-SEARCH * HTTP/1.1\r\n",
            b"FOO http://a/ HTTP/1.1\n",
            b"CONNECT a:443 HTTP/1.1\r\n",
            // 要求行の前の空行（RFC 9112 §2.2）
            b"\r\nGET /admin HTTP/1.1\r\n",
            // HTTP の処理が 400 で断る形も、L4 へは渡さない
            b"GET /a\x01b HTTP/1.1\r\n",
            b"FOO /a b HTTP/1.1\r\n",
            b"GET HTTP/1.1\r\n",
        ] {
            let shown = String::from_utf8_lossy(line);
            assert_eq!(classify(line), Some(Detected::Http1), "{shown:?}");
        }
        // 登録済みのメソッドは、どこで切れても続きを待つ
        let line = b"PROPFIND /a HTTP/1.1\r\n";
        for n in 1..line.len() {
            assert_eq!(classify(&line[..n]), None, "{n}");
        }
        // 登録の無いメソッドは、メソッドの後ろで切れた時
        let line = b"BREW /a HTTP/1.1\r\n";
        for n in 5..line.len() {
            assert_eq!(classify(&line[..n]), None, "{n}");
        }
    }

    /// B-1157: HTTP でないプロトコルの最初のバイト列は、続きを待たずに `Other`（送り手は返事を待っているかもしれない）
    #[test]
    fn b1157_other_protocols_are_not_taken_for_http() {
        for bytes in [
            &b"SSH-2.0-OpenSSH_9.6 Ubuntu\r\n"[..],
            b"SSH-2.0-OpenSSH_9.6 Ub",
            b"SSH-2.0-Go\r\n",
            b"PROXY TCP4 192.0.2.1 192.0.2.2 1234 80\r\n",
            b"PROXY TCP4 192.0",
            b"\r\n\r\n\x00\r\nQUIT\n",
            // MySQL（クライアントの最初のパケット。長さの下位が `J`）
            b"J\x00\x00\x01\x85\xa6\xff\x01",
            // Redis（RESP と 1 行の命令）
            b"*1\r\n$4\r\nPING\r\n",
            b"PING\r\n",
            b"SET key value\r\n",
            b"GET key\r\n",
            // PostgreSQL・AMQP・NATS・memcached・SIP・RTSP
            b"\x00\x00\x00\x08\x04\xd2\x16\x2f",
            b"AMQP\x00\x00\x09\x01",
            b"CONNECT {\"verbose\":false}\r\n",
            b"gets key\r\n",
            b"REGISTER sip:a SIP/2.0\r\n",
            b"OPTIONS rtsp://a/ RTSP/1.0\r\n",
            // 行を終えずに返事を待つ物（JDWP・Hazelcast・git）
            b"JDWP-Handshake",
            b"HZC",
            b"0032git-upload-pack /a.git\x00host=a\x00",
            b"LOGIN user",
            b"FOO / HTTP/2.0\r\n",
            b" / HTTP/1.1\r\n",
            b"FOO\t/ HTTP/1.1\r\n",
            b"\r\n",
        ] {
            let shown = String::from_utf8_lossy(bytes);
            assert_eq!(classify(bytes), Some(Detected::Other), "{shown:?}");
        }
        // HTTP/2 の前置きと TLS は今までどおり
        for n in 1..H2_PREFACE.len() {
            assert_eq!(classify(&H2_PREFACE[..n]), None, "{n}");
        }
        assert_eq!(classify(H2_PREFACE), Some(Detected::H2c));
        assert_eq!(classify(b"PRI * HTTP/2.0\r\n\r\nXX"), Some(Detected::Other));
        assert_eq!(classify(b"\x16\x03"), None);
    }

    /// B-1157: 窓を超えても終わらない要求行は HTTP。制御文字の在る物は違う
    #[test]
    fn b1157_a_request_line_longer_than_the_window_is_http() {
        for method in ["GET", "BREW"] {
            let mut line = format!("{method} /").into_bytes();
            line.resize(REQUEST_LINE_WINDOW, b'a');
            assert_eq!(classify(&line), None);
            line.push(b'a');
            assert_eq!(classify(&line), Some(Detected::Http1));
            line[100] = 0;
            assert_eq!(classify(&line), Some(Detected::Other));
        }
    }

    /// [`drip`] に渡す検出の期限
    pub(crate) const DRIP_LIMIT: Duration = Duration::from_millis(400);

    /// 終わらない要求行（[`drip`] で送る）
    pub(crate) fn long_request_line() -> &'static [u8] {
        let mut line = b"GET /".to_vec();
        line.resize(120, b'a');
        line.leak()
    }

    /// `bytes` を 1 バイトずつ 50 ミリ秒おきに送る接続（送り終えるまで 5 秒より長い）を分類し、期限で終わることを見る
    // 理由付き allow: 試験のクライアントは、別のスレッドの同期のソケット（データプレーンの外）
    #[allow(clippy::disallowed_methods)]
    pub(crate) async fn drip<F: std::future::Future<Output = (Detected, Vec<u8>)>>(
        bytes: &'static [u8],
        classify: impl FnOnce(TcpStream) -> F,
    ) -> Detected {
        use std::io::Write;
        assert!(bytes.len() > 100);
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        c.set_nodelay(true).unwrap();
        let (s, _) = l.accept().unwrap();
        let client = std::thread::spawn(move || {
            for b in bytes {
                if c.write_all(&[*b]).is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let start = Instant::now();
        let (det, read) = classify(crate::mesh::testing::rt(s)).await;
        let took = start.elapsed();
        assert!(took < Duration::from_secs(3), "{took:?}");
        assert!(!read.is_empty() && bytes.starts_with(&read), "{read:?}");
        client.join().unwrap();
        det
    }

    /// B-1159: 期限は検出の全体で 1 つ。少しずつ送っても延びない。途中の要求行は HTTP、途中の ClientHello は `Other`
    #[test]
    fn b1159_the_deadline_covers_the_whole_detection() {
        #[cfg(veil_rt_uring)]
        if crate::runtime::IoUring::new(8, 0).is_err() {
            eprintln!("io_uring unavailable; skipping");
            return;
        }
        let hello: &'static [u8] = client_hello(Some(&"a".repeat(100)), &[]).leak();
        crate::runtime::block_on(async move {
            for (bytes, want) in [
                (long_request_line(), Detected::Http1),
                (hello, Detected::Other),
            ] {
                let sniffed = |s: TcpStream| async move { sniff(&s, Some(DRIP_LIMIT)).await };
                assert_eq!(drip(bytes, sniffed).await, want);
            }
        });
    }
}
