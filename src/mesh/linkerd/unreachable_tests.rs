//! B-1151・B-1026: ポリシーが届かない・読めない間の扱い。偽の制御プレーン（平文の HTTP/2）の答えを、本物の購読
//! （[`watch_outbound`]・[`watch_inbound`]）に読ませ、接続を `conn::outbound`・`conn::inbound` に通して見る。

// 理由付き allow: 試験の制御プレーンは、別のスレッドの同期のソケット（データプレーンの外）
#![allow(clippy::disallowed_methods)]

use super::failure_tests::{
    backend, dial, echo, exchange, first, forbidden, forward, no_runtime, opaque, policy, target,
};
use super::route_hosts_tests::authz;
use super::*;
use crate::http2::frame::{Frame, FrameDecoder, FrameEncoder};
use crate::http2::hpack::HpackEncoder;
use crate::http2::settings::defaults;
use crate::mesh::linkerd::conn;
use crate::mesh::testing::rt;
use crate::mesh::wire::take_told;
use futures::future::join_all;
use prost::Message;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::sync::atomic::AtomicUsize;

/// 応答 1 つの中身
#[derive(Clone)]
pub(super) enum Act {
    /// gRPC のメッセージ 1 つ
    Message(Vec<u8>),
    /// grpc-status で終える（grpc-message は購読ごとに違う）
    Status(u32),
    /// gRPC でない HTTP の応答で終える
    Http(&'static [u8]),
    /// RST_STREAM
    Reset,
    /// 答えた後に、接続ごと閉じる
    Close,
}
use Act::{Close, Http, Message as Msg, Reset, Status};

/// protobuf として読めないメッセージ
pub(super) fn bad() -> Act {
    Msg(vec![0xff])
}

/// 購読 1 回への答え。終わりの無い物は、ストリームを開いたままにする
pub(super) type Answer = Vec<Act>;

pub(super) struct Control {
    pub(super) cfg: Arc<Config>,
    /// 購読ごとの答え。最後の物は繰り返す
    answers: Arc<Mutex<VecDeque<Answer>>>,
    /// 答え終えた購読の数
    served: Arc<AtomicUsize>,
}

impl Control {
    /// `answers` を順に答える制御プレーン
    pub(super) fn new(default_policy: &str, answers: Vec<Answer>) -> Self {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let ctl = Self::at(addr, default_policy);
        ctl.plug(&l, &policy_target(&ctl.cfg), answers);
        ctl
    }

    /// `answers` を順に答える、宛先の制御プレーン
    pub(super) fn destination(answers: Vec<Answer>) -> Self {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let mut ctl = Self::at(addr, "deny");
        let mut cfg = Config::for_test("deny");
        cfg.dst_addr = addr.to_string();
        ctl.cfg = Arc::new(cfg);
        let dst = CtlTarget {
            addr: ctl.cfg.dst_addr.clone(),
            name: String::new(),
            client_cert: true,
        };
        ctl.plug(&l, &dst, answers);
        ctl
    }

    /// `l` への接続を 1 本張り、`target` の呼び出しに使わせて、`answers` を答える
    pub(super) fn plug(&self, l: &std::net::TcpListener, target: &CtlTarget, answers: Vec<Answer>) {
        let c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (s, _) = l.accept().unwrap();
        *self.answers.lock().unwrap() = answers.into();
        control::use_plain_connection(target, rt(c));
        let (answers, served) = (self.answers.clone(), self.served.clone());
        std::thread::spawn(move || serve(s, &answers, &served));
    }

    /// 繋がらない制御プレーン
    pub(super) fn unreachable(default_policy: &str) -> Self {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        Self::at(l.local_addr().unwrap(), default_policy)
    }

    pub(super) fn at(addr: SocketAddr, default_policy: &str) -> Self {
        let mut cfg = Config::for_test(default_policy);
        cfg.policy_addr = addr.to_string();
        Control {
            cfg: Arc::new(cfg),
            answers: Default::default(),
            served: Default::default(),
        }
    }

    /// 次の購読から `answer` を答える
    pub(super) fn answer(&self, answer: Answer) {
        *self.answers.lock().unwrap() = VecDeque::from([answer]);
    }

    /// 購読があと `n` 回答えられ、その答えが処理されるまで待つ（次の購読は、前の答えの処理の後に来る）
    pub(super) async fn settle(&self, n: usize) {
        let want = self.served.load(Ordering::SeqCst) + n + 1;
        wait_for("the subscriptions", || {
            self.served.load(Ordering::SeqCst) >= want
        })
        .await;
    }
}

pub(super) async fn wait_for(what: &str, done: impl Fn() -> bool) {
    let start = std::time::Instant::now();
    while !done() {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "timed out: {what}"
        );
        crate::runtime::time::sleep(Duration::from_millis(2)).await;
    }
}

/// 偽の制御プレーンの接続 1 本。相手が閉じるまで、要求が終わったストリームへ順に答える
fn serve(
    mut s: std::net::TcpStream,
    answers: &Mutex<VecDeque<Answer>>,
    served: &AtomicUsize,
) -> Option<()> {
    let enc = FrameEncoder::new(defaults::MAX_FRAME_SIZE);
    let dec = FrameDecoder::new(1 << 20);
    let mut hpack = HpackEncoder::new(4096);
    s.read_exact(&mut [0u8; 24]).ok()?;
    s.write_all(&enc.encode_settings(&[], false)).ok()?;
    loop {
        let mut h = [0u8; 9];
        s.read_exact(&mut h).ok()?;
        let header = dec.decode_header(&h).ok()?;
        let mut payload = vec![0u8; header.length as usize];
        s.read_exact(&mut payload).ok()?;
        let id = match dec.decode(&header, &payload).ok()? {
            Frame::Settings { ack: false, .. } => {
                s.write_all(&enc.encode_settings_ack()).ok()?;
                continue;
            }
            Frame::Data {
                stream_id,
                end_stream: true,
                ..
            } => stream_id,
            _ => continue,
        };
        let answer = {
            let mut q = answers.lock().unwrap();
            if q.len() > 1 {
                q.pop_front()?
            } else {
                q.front()?.clone()
            }
        };
        let nth = served.fetch_add(1, Ordering::SeqCst).to_string();
        let mut out = Vec::new();
        let mut opened = false;
        let mut close = false;
        let mut head = |out: &mut Vec<u8>, fields: &[(&[u8], &[u8])], end| {
            let fields: Vec<_> = fields.iter().map(|(n, v)| (*n, *v, false)).collect();
            let block = hpack.encode(&fields).unwrap();
            enc.encode_headers_into(out, id, &block, end, true, None);
        };
        const OK: (&[u8], &[u8]) = (b":status", b"200");
        for act in answer {
            match act {
                Msg(m) => {
                    if !std::mem::replace(&mut opened, true) {
                        head(&mut out, &[OK], false);
                    }
                    let mut frame = vec![0];
                    frame.extend((m.len() as u32).to_be_bytes());
                    frame.extend(m);
                    enc.encode_data_into(&mut out, id, &frame, false);
                }
                Status(code) => {
                    let code = code.to_string();
                    let status: [(&[u8], &[u8]); 3] = [
                        OK,
                        (b"grpc-status", code.as_bytes()),
                        (b"grpc-message", nth.as_bytes()),
                    ];
                    // メッセージの後ならトレーラー、前なら HEADERS だけの応答
                    head(&mut out, &status[usize::from(opened)..], true);
                }
                Http(status) => head(&mut out, &[(b":status", status)], true),
                Reset => out.extend(enc.encode_rst_stream(id, 2)),
                Close => close = true,
            }
        }
        s.write_all(&out).ok()?;
        if close {
            // 読み残しのある close は RST になって、答えが失われ得るので、書く側だけ閉じて読み切る
            s.shutdown(std::net::Shutdown::Write).ok()?;
            std::io::copy(&mut s, &mut std::io::sink()).ok()?;
            return Some(());
        }
    }
}

pub(super) fn run<F: std::future::Future<Output = ()> + 'static>(f: F) {
    if no_runtime() {
        return;
    }
    // 試験を 1 スレッドで回すと、前の試験の印がこのスレッドに残る
    UNREACHABLE.set(0);
    SAID_UNREACHABLE.with(|s| s.borrow_mut().clear());
    super::super::identity::READY.store(true, Ordering::Relaxed);
    crate::runtime::block_on(f);
    crate::runtime::shutdown_thread();
}

/// `dst` へ送る L4 のポリシー（`deny` なら拒否）
pub(super) fn out_policy(dst: SocketAddr, deny: bool) -> Act {
    let filters = if deny { vec![forbidden()] } else { Vec::new() };
    let kind = opaque(&filters, first(vec![backend(forward(dst), &[])]));
    Msg(policy(Some(kind)).encode_to_vec())
}

/// L4 のポートのポリシー（`open` なら誰でも許す）
pub(super) fn in_policy(open: bool) -> Act {
    let srv = p::Server {
        protocol: Some(p::InboundProtocol {
            kind: Some(p::inbound_protocol::Kind::Opaque(p::Empty {})),
        }),
        authorizations: match open {
            true => p::leaves(&[authz(None)]),
            false => Vec::new(),
        },
        ..Default::default()
    };
    Msg(srv.encode_to_vec())
}

/// 警告の行のうち、`what` のもの
pub(super) fn told_about(told: &std::collections::BTreeSet<String>, what: &str) -> Vec<String> {
    let what = format!("{what}: ");
    told.iter().filter(|l| l.contains(&what)).cloned().collect()
}

/// 誤りの種類が、呼び手まで残る
#[test]
fn b1151_call_errors_keep_their_kind() {
    run(async {
        let ctl = Control::new(
            "deny",
            vec![
                vec![Status(14)],
                vec![in_policy(true), Status(5)],
                vec![bad()],
                vec![Http(b"503")],
                vec![Reset],
                vec![Status(0)],
                vec![],
            ],
        );
        let ct = policy_target(&ctl.cfg);
        let subscribe = || async {
            control::call(&ct, INBOUND_WATCH, &p::PortSpec::default())
                .await
                .unwrap()
        };
        async fn next(c: &mut control::Call) -> Result<Option<p::Server>, CallError> {
            c.next(Duration::from_millis(500)).await
        }
        let status = |code, n: &str| Err(CallError::Status(code, n.into()));
        assert_eq!(next(&mut subscribe().await).await, status(14, "0"));
        let mut c = subscribe().await;
        assert!(matches!(next(&mut c).await, Ok(Some(_))));
        assert_eq!(next(&mut c).await, status(5, "1"));
        let got = next(&mut subscribe().await).await;
        assert!(matches!(got, Err(CallError::Decode(_))), "{got:?}");
        for name in ["HTTP 503", "reset"] {
            let got = next(&mut subscribe().await).await;
            assert!(matches!(got, Err(CallError::Other(_))), "{name}: {got:?}");
        }
        assert_eq!(next(&mut subscribe().await).await, Ok(None));
        // 期限
        let got = next(&mut subscribe().await).await;
        assert!(matches!(got, Err(CallError::Other(_))), "{got:?}");
    });
}

/// 閉じる設定（行き先の無い L4）が入っている = 新しい接続は、ポリシーを待たずに閉じる
pub(super) fn closing(t: &OutTarget) -> bool {
    matches!(
        t.cfg.load().as_deref(),
        Some(OutCfg::Opaque(tp)) if tp.clusters.is_empty()
    )
}

/// このスレッドが出した、制御プレーンへ届かない警告
pub(super) fn said_unreachable() -> Vec<String> {
    SAID_UNREACHABLE.with(|s| s.borrow().clone())
}

/// `answer`（`None` は繋がらない）で終わる試みの後は、閉じる設定が入り、平文で先へ送らず、警告は 1 回。`told` は、その
/// 警告が宛先の行か（答えの在る誤り）、制御プレーンへ届かない行か
async fn assert_closes(answer: Option<Answer>, told: bool) {
    let _ = take_told();
    let (dst, passed) = echo(b'D');
    let answers = answer.is_some();
    let ctl = match answer {
        Some(a) => Control::new("all-unauthenticated", vec![a]),
        None => Control::unreachable("all-unauthenticated"),
    };
    let t = target(dst);
    crate::runtime::spawn(watch_outbound(ctl.cfg.clone(), dst));
    wait_for("a setting", || t.cfg.load().is_some()).await;
    assert!(closing(&t), "the destination is not closed");
    // 再試行を重ねてから見る
    if answers {
        ctl.settle(2).await;
    } else {
        crate::runtime::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(closing(&t), "the destination did not stay closed");
    assert_eq!(dial(dst, b"ping", true).await, b"");
    assert_eq!(passed.load(Ordering::SeqCst), 0, "reached in plaintext");
    let got = told_about(&take_told(), &format!("outbound policy for {dst}"));
    let lost = said_unreachable();
    if told {
        assert_eq!(got.len(), 1, "{got:?}");
        assert!(got[0].ends_with(CLOSED), "{got:?}");
        assert!(lost.is_empty(), "{lost:?}");
    } else {
        assert!(got.is_empty(), "{got:?}");
        assert_eq!(lost.len(), 1, "{lost:?}");
        assert!(
            lost[0].ends_with("have not been answered yet are closed"),
            "{lost:?}"
        );
    }
}

#[test]
fn b1151_unavailable_closes_new_connections() {
    run(assert_closes(Some(vec![Status(14)]), true));
}

#[test]
fn b1151_an_unreadable_first_policy_closes_new_connections() {
    run(assert_closes(Some(vec![bad()]), true));
}

#[test]
fn b1151_a_cut_subscription_closes_new_connections() {
    run(assert_closes(Some(vec![Reset]), false));
}

#[test]
fn b1151_an_unreachable_controller_closes_new_connections() {
    run(assert_closes(None, false));
}

#[test]
fn b1151_a_stream_without_a_policy_closes_new_connections() {
    run(assert_closes(Some(vec![Status(0)]), false));
}

/// 閉じた後でも、「無い」の答えが来れば元の宛先へ、ポリシーが来ればそのポリシーで動く
#[test]
fn b1151_a_closed_destination_follows_the_next_answer() {
    run(async {
        join_all([false, true].into_iter().map(|with_policy| async move {
            let (dst, _) = echo(b'D');
            let (other, _) = echo(b'E');
            let ctl = Control::new("all-unauthenticated", vec![vec![Status(14)]]);
            let t = target(dst);
            crate::runtime::spawn(watch_outbound(ctl.cfg.clone(), dst));
            wait_for("the closing setting", || closing(&t)).await;
            let (next, want): (Act, &[u8]) = if with_policy {
                (out_policy(other, false), b"Eping")
            } else {
                (Status(5), b"Dping")
            };
            ctl.answer(vec![next]);
            wait_for("the next answer", || !closing(&t)).await;
            assert_eq!(dial(dst, b"ping", true).await, want, "{with_policy}");
        }))
        .await;
    });
}

/// 元の宛先へ送るのは、制御プレーンが「無い」と答えた時だけ。ほかの間は閉じ、ポリシーが届けば次の接続から動く
#[test]
fn b1151_only_an_absent_policy_passes_to_the_destination() {
    run(async {
        let cases = [
            ("not found", Some(vec![Status(5)]), true),
            ("unimplemented", Some(vec![Status(12)]), true),
            ("deadline exceeded", Some(vec![Status(4)]), false),
            ("permission denied", Some(vec![Status(7)]), false),
            ("unavailable", Some(vec![Status(14)]), false),
            ("undecodable", Some(vec![bad()]), false),
            ("HTTP 404", Some(vec![Http(b"404")]), false),
            ("reset", Some(vec![Reset]), false),
            ("ended without a policy", Some(vec![Status(0)]), false),
            ("silent", Some(vec![]), false),
            ("unreachable", None, false),
        ];
        join_all(cases.into_iter().map(|(name, answer, passes)| async move {
            let (dst, passed) = echo(b'D');
            let arrives = answer.as_ref().is_some_and(|a| !a.is_empty());
            let ctl = match answer {
                Some(a) => Control::new("all-unauthenticated", vec![a]),
                None => Control::unreachable("all-unauthenticated"),
            };
            let t = target(dst);
            crate::runtime::spawn(watch_outbound(ctl.cfg.clone(), dst));
            let got = dial(dst, b"ping", true).await;
            if passes {
                assert_eq!(got, b"Dping", "{name}");
                return;
            }
            assert_eq!(got, b"", "{name}");
            assert_eq!(
                passed.load(Ordering::SeqCst),
                0,
                "{name}: reached in plaintext"
            );
            if arrives {
                ctl.answer(vec![out_policy(dst, false)]);
                wait_for(name, || t.cfg.load().is_some() && !closing(&t)).await;
                assert_eq!(dial(dst, b"ping", true).await, b"Dping", "{name}");
            }
        }))
        .await;
    });
}

/// 「無い」の答えの後に読めないポリシーが届けば、素通しを続けない。「無い」の後に届かなくなっただけなら、前の答えのまま
#[test]
fn b1151_an_unreadable_policy_ends_the_pass_through() {
    run(async {
        let (dst, passed) = echo(b'D');
        let ctl = Control::new("all-unauthenticated", vec![vec![Status(5)]]);
        target(dst);
        crate::runtime::spawn(watch_outbound(ctl.cfg.clone(), dst));
        assert_eq!(dial(dst, b"ping", true).await, b"Dping");
        for then in [Status(14), Reset, Status(0)] {
            ctl.answer(vec![then]);
            ctl.settle(1).await;
            assert_eq!(dial(dst, b"ping", true).await, b"Dping");
        }
        ctl.answer(vec![bad()]);
        ctl.settle(1).await;
        assert_eq!(dial(dst, b"ping", true).await, b"");
        assert_eq!(passed.load(Ordering::SeqCst), 4);
    });
}

/// 読めたポリシーの後は、読めない応答・切断・「無い」の答えのどれでも、前のポリシーのまま
#[test]
fn b1151_outbound_keeps_a_policy_it_has_read() {
    run(async {
        let cases = [
            ("undecodable", false, bad(), bad()),
            ("cut", false, Status(14), Status(14)),
            ("denied, then absent", true, Status(0), Status(5)),
        ];
        join_all(
            cases
                .into_iter()
                .map(|(name, deny, then, later)| async move {
                    let (dst, passed) = echo(b'D');
                    let ctl = Control::new(
                        "all-unauthenticated",
                        vec![vec![out_policy(dst, deny), then], vec![later]],
                    );
                    let t = target(dst);
                    crate::runtime::spawn(watch_outbound(ctl.cfg.clone(), dst));
                    ctl.settle(3).await;
                    assert!(t.cfg.load().is_some(), "{name}");
                    let want: &[u8] = if deny { b"" } else { b"Dping" };
                    assert_eq!(dial(dst, b"ping", true).await, want, "{name}");
                    assert_eq!(passed.load(Ordering::SeqCst), usize::from(!deny), "{name}");
                }),
        )
        .await;
    });
}

/// 読めない応答（文が変わっても）と、「無い」でない状態は、警告 1 回。「無い」は警告に出さない。切断は購読ごとの行を出さない
/// （制御プレーンへ届かない行になる）
#[test]
fn b1151_a_failing_subscription_is_told_once() {
    run(async {
        let _ = take_told();
        // （答え、outbound の警告に含まれる文、inbound の同じもの。空は警告なし）
        let unreadable = "invalid message";
        let status = "grpc-status 14";
        let cases = [
            (vec![vec![bad()]], unreadable, unreadable),
            (
                vec![vec![bad()], vec![Msg(vec![0x0a, 0x05])]],
                unreadable,
                unreadable,
            ),
            (vec![vec![Status(14)]], status, status),
            (vec![vec![Status(5)]], "", ""),
            (vec![vec![Reset]], "", ""),
        ];
        let lines = join_all(cases.into_iter().map(|(answers, out, inn)| async move {
            let (dst, _) = echo(b'D');
            let ctl = Control::new("deny", answers.clone());
            target(dst);
            in_target(dst.port());
            crate::runtime::spawn(watch_outbound(ctl.cfg.clone(), dst));
            ctl.settle(3).await;
            let ctl = Control::new("deny", answers);
            crate::runtime::spawn(watch_inbound(ctl.cfg.clone(), dst.port()));
            ctl.settle(3).await;
            (dst, out, inn)
        }))
        .await;
        let told = take_told();
        for (dst, out, inn) in lines {
            for (what, want) in [
                (format!("outbound policy for {dst}"), out),
                (format!("inbound policy for port {}", dst.port()), inn),
            ] {
                let got = told_about(&told, &what);
                assert_eq!(got.len(), usize::from(!want.is_empty()), "{what}: {got:?}");
                assert!(got.iter().all(|l| l.contains(want)), "{what}: {got:?}");
            }
        }
    });
}

/// ポート `port` の設定の置き場
pub(super) fn in_target(port: u16) -> Arc<InPort> {
    let new = Arc::new(InPort {
        cfg: ArcSwapOption::empty(),
    });
    IN.rcu(|m| {
        let mut m = (**m).clone();
        m.insert(port, new.clone());
        m
    });
    new
}

/// アプリ `dst` への接続を inbound の道に通し、アプリへ届いたか
async fn knock(cfg: &Arc<Config>, dst: SocketAddr) -> bool {
    let cfg = cfg.clone();
    let serve = |s, peer| async move { conn::inbound(&cfg, s, peer, dst).await };
    let got = exchange(&[b"\x00\x01ping"], true, serve).await;
    assert!(got.is_empty() || got == b"D\x00\x01ping", "{got:?}");
    !got.is_empty()
}

/// 最初の応答が読めなければ、既定のポリシーで許さずに断る。届かないだけなら既定のポリシー。読めたポリシーの後は、そのまま
#[test]
fn b1151_inbound_refuses_only_an_unreadable_first_policy() {
    const ANY: &str = "all-unauthenticated";
    run(async {
        let kept = |open, then| vec![in_policy(open), then];
        let cases = [
            ("undecodable", ANY, vec![vec![bad()]], false),
            ("unavailable", ANY, vec![vec![Status(14)]], true),
            ("not found", ANY, vec![vec![Status(5)]], true),
            ("reset", ANY, vec![vec![Reset]], true),
            (
                "undecodable after the default",
                ANY,
                vec![vec![Status(14)], vec![bad()]],
                false,
            ),
            (
                "undecodable, then unavailable",
                ANY,
                vec![vec![bad()], vec![Status(14)]],
                false,
            ),
            (
                "undecodable after a policy",
                "deny",
                vec![kept(true, bad()), vec![bad()]],
                true,
            ),
            (
                "cut after a policy",
                ANY,
                vec![kept(false, Status(0)), vec![Status(14)]],
                false,
            ),
        ];
        join_all(
            cases
                .into_iter()
                .map(|(name, default, answers, open)| async move {
                    let (dst, _) = echo(b'D');
                    let ctl = Control::new(default, answers);
                    in_target(dst.port());
                    crate::runtime::spawn(watch_inbound(ctl.cfg.clone(), dst.port()));
                    ctl.settle(3).await;
                    assert_eq!(knock(&ctl.cfg, dst).await, open, "{name}");
                    // 読めるポリシーが届けば、それで動く
                    ctl.answer(vec![in_policy(!open)]);
                    let start = std::time::Instant::now();
                    while knock(&ctl.cfg, dst).await == open {
                        assert!(start.elapsed() < Duration::from_secs(20), "{name}");
                        crate::runtime::time::sleep(Duration::from_millis(20)).await;
                    }
                }),
        )
        .await;
        for (default, open) in [(ANY, true), ("deny", false)] {
            let (dst, _) = echo(b'D');
            let ctl = Control::unreachable(default);
            let t = in_target(dst.port());
            crate::runtime::spawn(watch_inbound(ctl.cfg.clone(), dst.port()));
            wait_for("the default policy", || t.cfg.load().is_some()).await;
            assert_eq!(knock(&ctl.cfg, dst).await, open, "unreachable, {default}");
        }
    });
}

/// 見直しの確かめ（入れない）: 上限を超えた接続は、既定のポリシーが許可でも、アプリへ届かない
#[test]
fn rm30_an_inbound_connection_over_the_cap_does_not_reach_the_app() {
    run(async {
        let (dst, hits) = echo(b'D');
        let ctl = Control::unreachable("all-unauthenticated");
        in_target(dst.port());
        let held: Vec<_> = (0..MAX_WAITING).map_while(|_| Waiting::enter()).collect();
        assert!(!knock(&ctl.cfg, dst).await, "reached the app");
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        drop(held);
        // 枠が空けば、3 秒の後に既定のポリシーで通る
        assert!(knock(&ctl.cfg, dst).await);
    });
}

/// 見直しの確かめ（入れない）: inbound の待ちが枠を使い切っても、outbound の新しい宛先は待てるか
#[test]
fn rm30_inbound_waiters_leave_room_for_outbound() {
    run(async {
        let port = 21;
        in_target(port);
        for _ in 0..MAX_WAITING {
            crate::runtime::spawn(async move {
                let _ = inbound(port).await;
            });
        }
        wait_for("the waiters", || WAITING.get() == MAX_WAITING).await;
        let dst: SocketAddr = "192.0.2.130:1001".parse().unwrap();
        let t = target(dst);
        crate::runtime::spawn(async move {
            crate::runtime::time::sleep(Duration::from_millis(20)).await;
            t.cfg.store(Some(Arc::new(OutCfg::Opaque(refuse_tcp()))));
        });
        assert!(
            outbound(dst).await.is_some(),
            "an outbound connection was closed because inbound connections are waiting"
        );
    });
}

/// 見直しの確かめ（入れない）: 管理ポートへの HTTP/2 の接続 1 本が使う枠
#[test]
fn rm30_one_admin_connection_holds_one_place() {
    run(async {
        let cfg = Arc::new(Config::for_test("deny"));
        let _ = conn::CONFIG.set(cfg.clone());
        in_target(cfg.admin_addr.port());
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (s, _) = l.accept().unwrap();
        crate::runtime::spawn(async move {
            let peer = "10.1.2.3:4000".parse().unwrap();
            let dst = "10.0.0.5:4191".parse().unwrap();
            crate::mesh::linkerd::admin::serve(&cfg, rt(s), peer, dst).await;
        });
        let mut out = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
        out.extend_from_slice(&[0, 0, 0, 4, 0, 0, 0, 0, 0]);
        // GET http://a/metrics
        let block = b"\x82\x86\x04\x08/metrics\x01\x01a";
        for i in 0..100u32 {
            out.extend_from_slice(&[0, 0, block.len() as u8, 1, 5]);
            out.extend_from_slice(&(2 * i + 1).to_be_bytes());
            out.extend_from_slice(block);
        }
        c.write_all(&out).unwrap();
        let start = Instant::now();
        while WAITING.get() < 100 && start.elapsed() < Duration::from_secs(2) {
            crate::runtime::time::sleep(Duration::from_millis(2)).await;
        }
        let open = WAITING.get();
        drop(c);
        crate::runtime::time::sleep(Duration::from_millis(300)).await;
        let closed = WAITING.get();
        assert!(
            open == 1,
            "one connection holds {open} places, and {closed} after it was closed"
        );
    });
}
