//! 名前に `_` を含む要求のヘッダとトレーラの扱い（HCM の `headers_with_underscores_action`。B-1306）を、上流とミラーに届いた
//! バイト列と、応答のステータスで見る。以前は警告だけで素通しだった = 上流が `_` と `-` を同じに読むと、プロキシの付ける
//! 識別のヘッダを偽れた

use super::l7::ConnCtx;
use super::model::*;
use super::refresh_tests::{inner, publish_internal};
use super::route_condition_tests::no_runtime;
use super::testing::{
    h1_exchange, h2_request_to, recording_h2_upstream, socket_script, values, H2Event, Mesh, Opts,
    RawH2,
};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{mpsc, Arc};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(10);

fn mesh(names: UnderscoreNames, o: Opts) -> Mesh {
    let mut m = super::testing::mesh(o);
    let ctx = Arc::get_mut(&mut m.ctx).unwrap();
    Arc::get_mut(&mut ctx.hcm).unwrap().underscore_names = names;
    m
}

/// `got` が要求の全部（chunked の終わりのトレーラか、`content-length` の本文まで）か
fn whole_request(got: &[u8]) -> bool {
    let text = String::from_utf8_lossy(got);
    let Some((head, body)) = text.split_once("\r\n\r\n") else {
        return false;
    };
    if head.contains("transfer-encoding: chunked") {
        let last = body.starts_with("0\r\n") || body.contains("\r\n0\r\n");
        return last && body.ends_with("\r\n\r\n");
    }
    let len = head
        .split("\r\n")
        .find_map(|l| l.strip_prefix("content-length: "))
        .map_or(0, |v| v.parse().unwrap());
    body.len() >= len
}

/// 受けた要求（途中で切れた物も、切れた所まで）をそのまま渡す HTTP/1.1 の上流。接続ごとに 1 つ読み、全部届けば 200 で閉じる
fn recorder() -> (SocketAddr, mpsc::Receiver<String>) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        while let Ok((mut s, _)) = l.accept() {
            let _ = s.set_read_timeout(Some(WAIT));
            let mut got = Vec::new();
            while !whole_request(&got) {
                let mut b = [0u8; 4096];
                match s.read(&mut b) {
                    Ok(n) if n > 0 => got.extend_from_slice(&b[..n]),
                    _ => break,
                }
            }
            if tx.send(String::from_utf8_lossy(&got).into_owned()).is_err() {
                return;
            }
            if whole_request(&got) {
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                );
            }
        }
    });
    (addr, rx)
}

fn next(rx: &mpsc::Receiver<String>) -> String {
    rx.recv_timeout(WAIT).expect("a request at the upstream")
}

/// `chunked` の要求の本文の全部
fn body_of(request: &str) -> &str {
    request.split_once("\r\n\r\n").expect("a whole head").1
}

/// メッシュの HTTP/1.1 の接続 1 本に、`client` の台本を走らせる
async fn h1_script(ctx: &Arc<ConnCtx>, client: impl FnOnce(TcpStream) + Send + 'static) {
    let ctx = ctx.clone();
    let serve = |s: crate::runtime::tcp::TcpStream| async move {
        super::http1::serve(s, Vec::new(), ctx).await
    };
    socket_script(serve, |c| {
        c.set_read_timeout(Some(WAIT)).unwrap();
        c.set_nodelay(true).unwrap();
        client(c)
    })
    .await;
}

/// 接続の終わりまでに届いた応答のステータス。書く側を閉じてから読む
fn statuses(mut c: TcpStream) -> Vec<u16> {
    let _ = c.shutdown(std::net::Shutdown::Write);
    let mut got = Vec::new();
    // 読み残しの在るまま閉じられると、届いた応答の後に RST が見えることが在る
    let _ = c.read_to_end(&mut got);
    let text = String::from_utf8_lossy(&got).into_owned();
    text.match_indices("HTTP/1.1 ")
        .map(|(i, m)| text[i + m.len()..][..3].parse().unwrap())
        .collect()
}

/// ヘッダとトレーラを選べる HTTP/2 のクライアント（読むのと DATA は [`RawH2`]）
struct H2Client {
    raw: RawH2,
    s: TcpStream,
    enc: crate::http2::frame::FrameEncoder,
    henc: crate::http2::hpack::HpackEncoder,
}

impl H2Client {
    fn new(s: TcpStream) -> Self {
        let mut raw = RawH2::new(s.try_clone().unwrap());
        raw.flush();
        H2Client {
            raw,
            s,
            enc: crate::http2::frame::FrameEncoder::new(16384),
            henc: crate::http2::hpack::HpackEncoder::new(4096),
        }
    }

    fn block(&mut self, id: u32, fields: &[(&str, &str)], end: bool) {
        let list: Vec<(&[u8], &[u8], bool)> = fields
            .iter()
            .map(|(k, v)| (k.as_bytes(), v.as_bytes(), false))
            .collect();
        let block = self.henc.encode(&list).unwrap();
        let mut out = Vec::new();
        self.enc
            .encode_headers_into(&mut out, id, &block, end, true, None);
        self.s.write_all(&out).unwrap();
    }

    /// ストリーム `id` の応答の全部。先に断ったストリーム `refused` の、残りの本文を止める RST_STREAM(NO_ERROR) は飛ばす
    fn response(&mut self, id: u32, refused: u32) -> (u16, Vec<u8>) {
        loop {
            match self.raw.event() {
                H2Event::Reset(i, 0) if i == refused => {}
                H2Event::Head(i, status, false) if i == id => return (status, self.raw.body(id)),
                other => panic!("stream {id}: unexpected {other:?}"),
            }
        }
    }

    fn open(&mut self, id: u32, path: &str, more: &[(&str, &str)], end: bool) {
        let mut fields = vec![
            (":method", "POST"),
            (":scheme", "http"),
            (":path", path),
            (":authority", "svc"),
        ];
        fields.extend_from_slice(more);
        self.block(id, &fields, end);
    }
}

async fn h2(ctx: &Arc<ConnCtx>, client: impl FnOnce(H2Client) + Send + 'static) {
    let ctx = ctx.clone();
    let serve = |s: crate::runtime::tcp::TcpStream| async move {
        super::h2::serve(s, Vec::new(), ctx).await
    };
    socket_script(serve, |c| client(H2Client::new(c))).await;
}

const HEADERS: &[u8] = b"GET /bad HTTP/1.1\r\nhost: svc\r\nx-a: 1\r\nx_user: evil\r\nx-b: 2\r\n\
    X_User: evil2\r\n_z: 3\r\nx-c: under_score\r\n\r\n";
const FIELDS: &[(&[u8], &[u8])] = &[
    (b"x-a", b"1"),
    (b"x_user", b"evil"),
    (b"x-b", b"2"),
    (b"x_user", b"evil2"),
    (b"_z", b"3"),
    (b"x-c", b"under_score"),
];

/// 要求の頭の、試験が送ったヘッダの行（届いた順）
fn sent_lines(request: &str) -> Vec<&str> {
    let head = request.split("\r\n\r\n").next().unwrap();
    head.split("\r\n")
        .filter(|l| {
            let name = l.split(':').next().unwrap();
            ["x-a", "x-b", "x-c"].contains(&name) || name.contains('_')
        })
        .collect()
}

const ALL: [&str; 6] = [
    "x-a: 1",
    "x_user: evil",
    "x-b: 2",
    "x_user: evil2",
    "_z: 3",
    "x-c: under_score",
];
const DROPPED: [&str; 3] = ["x-a: 1", "x-b: 2", "x-c: under_score"];

/// 既定では今までどおり届き、除く設定では `_` の名前だけが（同じ名前の全部が）無くなる。ほかの順・値は変わらない。
/// ミラーにも同じ物が届く
#[test]
fn b1306_allow_forwards_and_drop_removes_the_names() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        for (names, want) in [
            (UnderscoreNames::Allow, &ALL[..]),
            (UnderscoreNames::Drop, &DROPPED[..]),
        ] {
            let (up, seen) = recorder();
            let (mirror, mirrored) = recorder();
            let m = mesh(
                names,
                Opts {
                    upstream: Some(up),
                    mirror: Some(mirror),
                    ..Opts::default()
                },
            );
            assert_eq!(h1_exchange(&m.ctx, &[HEADERS]).await[0].status, 200);
            assert_eq!(sent_lines(&next(&seen)), want, "HTTP/1.1 {names:?}");
            assert_eq!(sent_lines(&next(&mirrored)), want, "mirror {names:?}");
            let r = h2_request_to(&m.ctx, b"GET", b"/bad", FIELDS).await;
            assert_eq!(r.status, 200);
            assert_eq!(sent_lines(&next(&seen)), want, "HTTP/2 {names:?}");
            assert_eq!(sent_lines(&next(&mirrored)), want, "mirror {names:?}");
        }
    });
}

/// どの要求も断る認可（`_` を断る 400 が、認可の 403 より前に決まる事を見る）
fn deny_all() -> HttpFilterCfg {
    HttpFilterCfg::Rbac(Arc::new(RbacCfg {
        action: RbacAction::Deny,
        policies: vec![(
            "all".into(),
            RbacPolicy {
                permissions: vec![RbacPermission::Any],
                principals: vec![RbacPrincipal::Any],
            },
        )],
        shadow: false,
    }))
}

/// 断る設定: HTTP/1.1 は 400 で、同じ接続の次の要求は通る。上流とミラーは断った要求を見ず、認可にも掛けない
#[test]
fn b1306_reject_answers_400_before_everything() {
    if no_runtime() {
        return;
    }
    const GOOD: &[u8] = b"GET /good HTTP/1.1\r\nhost: svc\r\nx-c: under_score\r\n\r\n";
    crate::runtime::block_on(async {
        let (up, seen) = recorder();
        let (mirror, mirrored) = recorder();
        let o = Opts {
            upstream: Some(up),
            mirror: Some(mirror),
            ..Opts::default()
        };
        let m = mesh(UnderscoreNames::Reject, o);
        let got = h1_exchange(&m.ctx, &[HEADERS, GOOD]).await;
        assert_eq!((got[0].status, got[1].status), (400, 200));
        // 最初に届いたのは、通した要求
        assert!(next(&seen).starts_with("GET /good "));
        assert!(next(&mirrored).starts_with("GET /good "));

        let o = Opts {
            filters: vec![deny_all()],
            direct: Some((200, b"")),
            ..Opts::default()
        };
        let m = mesh(UnderscoreNames::Reject, o);
        let got = h1_exchange(&m.ctx, &[HEADERS, GOOD]).await;
        assert_eq!((got[0].status, got[1].status), (400, 403));
        assert_eq!(
            h2_request_to(&m.ctx, b"GET", b"/", FIELDS).await.status,
            400
        );
        assert_eq!(h2_request_to(&m.ctx, b"GET", b"/", &[]).await.status, 403);
        // gRPC の要求には、ほかの断りと同じく gRPC の形（INVALID_ARGUMENT）で返す
        let grpc: &[(&[u8], &[u8])] = &[(b"content-type", b"application/grpc"), (b"x_user", b"a")];
        let r = h2_request_to(&m.ctx, b"POST", b"/", grpc).await;
        assert_eq!(
            (r.status, values(&r.headers, "grpc-status")),
            (200, vec![&b"3"[..]])
        );
    });
}

/// 断る設定の HTTP/2: 断るのはそのストリームだけ。処理中のストリームと、同じ接続の次のストリームは通る
#[test]
fn b1306_reject_ends_only_that_h2_stream() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        let (up, seen) = recorder();
        let o = Opts {
            upstream: Some(up),
            ..Opts::default()
        };
        let m = mesh(UnderscoreNames::Reject, o);
        h2(&m.ctx, |mut c| {
            c.open(1, "/one", &[], false);
            // 本文の在る要求も、本文を待たずに断る
            c.open(3, "/bad", &[("x_user", "evil")], false);
            assert_eq!(c.raw.response(3).0, 400);
            c.raw.data(1, b"hello", true).flush();
            assert_eq!(c.response(1, 3), (200, b"ok".to_vec()));
            c.open(5, "/five", &[], true);
            assert_eq!(c.response(5, 3), (200, b"ok".to_vec()));
        })
        .await;
        assert!(next(&seen).starts_with("POST /one "));
        assert!(next(&seen).starts_with("POST /five "));
    });
}

/// `x_user: admin` の在る要求だけを許す認可
fn allow_admin() -> HttpFilterCfg {
    HttpFilterCfg::Rbac(Arc::new(RbacCfg {
        action: RbacAction::Allow,
        policies: vec![(
            "admin".into(),
            RbacPolicy {
                permissions: vec![RbacPermission::Header(HeaderMatch {
                    name: "x_user".into(),
                    kind: HeaderMatchKind::Str(StringMatcher::exact("admin")),
                    invert: false,
                    treat_missing_as_empty: false,
                })],
                principals: vec![RbacPrincipal::Any],
            },
        )],
        shadow: false,
    }))
}

/// 除く設定は認可より前: 除いたヘッダを条件にした許可の規則は、一致しない
#[test]
fn b1306_drop_comes_before_the_authorization() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        for (names, want) in [(UnderscoreNames::Allow, 200), (UnderscoreNames::Drop, 403)] {
            let o = Opts {
                filters: vec![allow_admin()],
                direct: Some((200, b"")),
                ..Opts::default()
            };
            let m = mesh(names, o);
            let req = b"GET / HTTP/1.1\r\nhost: svc\r\nx_user: admin\r\n\r\n";
            assert_eq!(h1_exchange(&m.ctx, &[req]).await[0].status, want);
            let h2 = h2_request_to(&m.ctx, b"GET", b"/", &[(b"x_user", b"admin")]).await;
            assert_eq!(h2.status, want);
        }
    });
}

const CHUNKED: &str = "POST /t HTTP/1.1\r\nhost: svc\r\ntransfer-encoding: chunked\r\n\r\n";
const TRAILERS: &str =
    "5;e=_x\r\nhel_o\r\n0\r\nx-a: 1\r\nx_t: 2\r\n folded: 3\r\nx-b: a_b\r\nx_u: 4\r\n\r\n";
/// [`TRAILERS`] から、名前に `_` を含む行（と、その続きの行）を除いた物
const TRAILERS_LEFT: &str = "5;e=_x\r\nhel_o\r\n0\r\nx-a: 1\r\nx-b: a_b\r\n\r\n";

/// HTTP/1.1 の上流へは、トレーラも中継する: 既定ではそのまま、除く設定では `_` の名前だけを除く（中身・拡張・値の `_` は
/// 触らない）。後ろに続けて届いた次の要求は、そのまま次の要求として読む
#[test]
fn b1306_drop_removes_trailers() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        for (names, want) in [
            (UnderscoreNames::Allow, TRAILERS),
            (UnderscoreNames::Drop, TRAILERS_LEFT),
        ] {
            let (up, seen) = recorder();
            let (mirror, mirrored) = recorder();
            let o = Opts {
                upstream: Some(up),
                mirror: Some(mirror),
                ..Opts::default()
            };
            let m = mesh(names, o);
            h1_script(&m.ctx, |mut c| {
                let next = "GET /next HTTP/1.1\r\nhost: svc\r\n\r\n";
                c.write_all(format!("{CHUNKED}{TRAILERS}{next}").as_bytes())
                    .unwrap();
                assert_eq!(statuses(c), [200, 200]);
            })
            .await;
            assert_eq!(body_of(&next(&seen)), want, "{names:?}");
            assert_eq!(body_of(&next(&mirrored)), want, "mirror {names:?}");
            assert!(next(&seen).starts_with("GET /next "));

            // リトライのために溜める上限を超える本文は、流しながら確かめる
            let big = format!("11170\r\n{}\r\n", "_".repeat(0x11170));
            let sent = format!("{CHUNKED}{big}{TRAILERS}");
            h1_script(&m.ctx, move |mut c| {
                c.write_all(sent.as_bytes()).unwrap();
                assert_eq!(statuses(c), [200]);
            })
            .await;
            assert!(body_of(&next(&seen)) == big + want, "big {names:?}");
        }
    });
}

/// 要求がどこで切れて届いても、除いた結果は同じ
#[test]
fn b1306_trailers_split_anywhere() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        let (up, seen) = recorder();
        let o = Opts {
            upstream: Some(up),
            ..Opts::default()
        };
        let m = mesh(UnderscoreNames::Drop, o);
        for at in 0..TRAILERS.len() {
            h1_script(&m.ctx, move |mut c| {
                let (a, b) = TRAILERS.split_at(at);
                c.write_all(format!("{CHUNKED}{a}").as_bytes()).unwrap();
                // 分けて読ませるためだけの間（続けて読まれても、結果は同じ）
                std::thread::sleep(Duration::from_millis(3));
                c.write_all(b.as_bytes()).unwrap();
                assert_eq!(statuses(c), [200], "split at {at}");
            })
            .await;
            assert_eq!(body_of(&next(&seen)), TRAILERS_LEFT, "split at {at}");
        }
    });
}

/// 断る設定のトレーラ: 要求の頭はもう上流へ出ているので、上流の要求を終わらせずに打ち切り、400 で閉じる。後ろに続けて届いた
/// 要求は処理しない。ミラーへは送らない。`_` の無いトレーラは通る
#[test]
fn b1306_reject_cuts_the_request_off_at_the_trailers() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        let (up, seen) = recorder();
        let (mirror, mirrored) = recorder();
        let o = Opts {
            upstream: Some(up),
            mirror: Some(mirror),
            ..Opts::default()
        };
        let m = mesh(UnderscoreNames::Reject, o);
        for (case, at) in [("at once", None), ("in two", Some(20))] {
            h1_script(&m.ctx, move |mut c| {
                let (a, b) = TRAILERS.split_at(at.unwrap_or(TRAILERS.len()));
                c.write_all(format!("{CHUNKED}{a}").as_bytes()).unwrap();
                if at.is_some() {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let next = "GET /next HTTP/1.1\r\nhost: svc\r\n\r\n";
                // 先に断られて閉じられていれば、書けないことが在る
                let _ = c.write_all(format!("{b}{next}").as_bytes());
                assert_eq!(statuses(c), [400], "{case}");
            })
            .await;
            let got = next(&seen);
            assert!(got.starts_with("POST /t "), "{case}: {got}");
            assert!(!whole_request(got.as_bytes()), "{case}: {got}");
            assert!(!got.contains("x_t"), "{case}: {got}");
        }
        h1_script(&m.ctx, |mut c| {
            c.write_all(format!("{CHUNKED}{TRAILERS_LEFT}").as_bytes())
                .unwrap();
            assert_eq!(statuses(c), [200]);
        })
        .await;
        assert_eq!(body_of(&next(&seen)), TRAILERS_LEFT);
        assert_eq!(body_of(&next(&mirrored)), TRAILERS_LEFT);
    });
}

/// HTTP/1.1 の要求を HTTP/2 の上流へ送る道は、トレーラを渡さない。断る設定では、ここでも断る
#[test]
fn b1306_trailers_to_an_h2_upstream() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        for (names, trailers, want) in [
            (UnderscoreNames::Drop, TRAILERS, 200),
            (UnderscoreNames::Reject, TRAILERS_LEFT, 200),
            (UnderscoreNames::Reject, TRAILERS, 400),
        ] {
            let (up, _seen) = recording_h2_upstream(1);
            let o = Opts {
                upstream: Some(up),
                proto: UpstreamProto::Http2,
                ..Opts::default()
            };
            let m = mesh(names, o);
            h1_script(&m.ctx, move |mut c| {
                c.write_all(format!("{CHUNKED}{trailers}").as_bytes())
                    .unwrap();
                assert_eq!(statuses(c), [want], "{names:?}");
            })
            .await;
        }
    });
}

/// HTTP/2 の要求のトレーラは、どの設定でも上流へ渡さない（本文は最後まで届く）
#[test]
fn b1306_h2_request_trailers_are_never_forwarded() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        for names in [
            UnderscoreNames::Allow,
            UnderscoreNames::Drop,
            UnderscoreNames::Reject,
        ] {
            let (up, seen) = recorder();
            let o = Opts {
                upstream: Some(up),
                ..Opts::default()
            };
            let m = mesh(names, o);
            h2(&m.ctx, |mut c| {
                c.open(1, "/t", &[], false);
                c.raw.data(1, b"hello", false).flush();
                c.block(1, &[("x_t", "1"), ("x-t", "2")], true);
                assert_eq!(c.raw.response(1), (200, b"ok".to_vec()));
                c.open(3, "/next", &[], true);
                assert_eq!(c.raw.event(), H2Event::Head(3, 200, false));
            })
            .await;
            let got = next(&seen);
            assert!(
                got.contains("hello") && whole_request(got.as_bytes()),
                "{got}"
            );
            assert!(!got.contains("x_t") && !got.contains("x-t"), "{got}");
        }
    });
}

/// 内部リスナー（HBONE の CONNECT の中身）で受けた要求にも、その受け口の設定が効く
#[test]
#[serial_test::serial(trust_gen)]
fn b1306_inner_connections_of_a_tunnel() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        for (names, want) in [
            (UnderscoreNames::Reject, vec![400]),
            (UnderscoreNames::Drop, vec![403]),
            (UnderscoreNames::Allow, vec![200]),
        ] {
            let o = Opts {
                filters: vec![allow_admin()],
                direct: Some((200, b"")),
                ..Opts::default()
            };
            let hcm = mesh(names, o).ctx.hcm.clone();
            publish_internal(Some(ChainAction::Http(hcm)));
            inner(move |mut c| {
                c.write_all(b"GET / HTTP/1.1\r\nhost: svc\r\nx_user: admin\r\n\r\n")
                    .unwrap();
                assert_eq!(statuses(c), want, "{names:?}");
            })
            .await;
        }
    });
    publish_internal(None);
}

// ---- probe R-b1306（main に入れない）----

/// ストリーム `id` の応答（`want`）の終わりまで読む。ほかの、先に断ったストリームへの RST_STREAM は数えて飛ばす
fn r_skip_resets(c: &mut H2Client, id: u32, want: u16) -> u32 {
    let mut n = 0;
    loop {
        match c.raw.event() {
            H2Event::Reset(..) => n += 1,
            H2Event::Head(i, status, end) if i == id => {
                assert_eq!(status, want, "stream {id}");
                if end {
                    return n;
                }
            }
            H2Event::Data(i, _, end) if i == id => {
                if end {
                    return n;
                }
            }
            other => panic!("stream {id}: unexpected {other:?} after {n} resets"),
        }
    }
}

/// 断ったストリームの本文が続けて届いても、接続とその受信ウィンドウは保つ
#[test]
fn r_b1306_refused_h2_bodies_return_the_window() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        let (up, seen) = recorder();
        let o = Opts {
            upstream: Some(up),
            ..Opts::default()
        };
        let m = mesh(UnderscoreNames::Reject, o);
        h2(&m.ctx, |mut c| {
            let (mut sent, mut resets) = (0u64, 0u32);
            for i in 0..300u32 {
                let id = 1 + 2 * i;
                c.open(id, "/bad", &[("x_user", "evil")], false);
                c.raw.data(id, &[b'x'; 16000], false).flush();
                sent += 16000;
                resets += r_skip_resets(&mut c, id, 400);
            }
            c.open(1001, "/last", &[], false);
            c.raw.data(1001, &[b'y'; 16000], true).flush();
            resets += r_skip_resets(&mut c, 1001, 200);
            eprintln!("r_b1306: resets {resets}");
            eprintln!("r_b1306: sent {sent} credit {}", c.raw.conn_credit);
            assert!(
                c.raw.conn_credit + 65535 > sent,
                "credit {}",
                c.raw.conn_credit
            );
        })
        .await;
        assert!(next(&seen).starts_with("POST /last "));
    });
}

/// B-1285 の形: 断ったストリームに、行き違いのトレーラが届く（gRPC でない、トレーラつきの要求）
#[test]
fn r_b1306_refused_h2_stream_with_trailers_in_flight() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        let (up, seen) = recorder();
        let o = Opts {
            upstream: Some(up),
            ..Opts::default()
        };
        let m = mesh(UnderscoreNames::Reject, o);
        h2(&m.ctx, |mut c| {
            c.open(1, "/bad", &[("x_user", "evil")], false);
            assert_eq!(c.raw.response(1).0, 400);
            assert_eq!(c.raw.event(), H2Event::Reset(1, 0));
            c.raw.data(1, b"late", false).flush();
            c.block(1, &[("x-t", "1")], true);
            c.open(3, "/next", &[], true);
            r_skip_resets(&mut c, 3, 200);
        })
        .await;
        assert!(next(&seen).starts_with("POST /next "));
    });
}
