//! 上流の接続のプール（HTTP/1.1・HTTP/2・HBONE）の試験: ある TLS の設定で張った接続を、別の設定を選んだ要求へ渡さない事
//! （B-1380・B-1381）、エンドポイントを持つクラスタへの HBONE のトンネルを断る事（B-1316）、もう引かれない接続を限られた
//! 時間で閉じる事（B-1384）

use super::hbone::{self, connect_internal, socketpair};
use super::model::*;
use super::refresh_tests::publish_internal;
use super::route_condition_tests::no_runtime;
use super::testing::{self, Opts};
use super::upstream::{h1_put, h1_take, h2_mux, pool_keys, sweep_pools, Picked, UpIo, SWEEP_EVERY};
use super::wire;
use crate::http2::frame::{Frame, FrameDecoder, FrameEncoder};
use crate::http2::settings::defaults;
use crate::http2::upstream_mux::{UpResp, UpStream};
use crate::runtime::io::AsyncWriteRentExt;
use crate::runtime::tcp::TcpStream;
use crate::runtime::time::sleep;
use bytes::Bytes;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// すぐ過ぎるアイドルの期限
const SHORT: Duration = Duration::from_millis(100);
/// 試験の間には過ぎないアイドルの期限
const LONG: Duration = Duration::from_secs(3600);
/// 閉じるのを待つ上限
const WAIT: Duration = Duration::from_secs(5);

fn cluster(tls: Option<Arc<UpstreamTls>>, idle_timeout: Duration) -> ClusterCfg {
    let o = Opts {
        tls,
        ..Opts::default()
    };
    let mut cfg = testing::mesh(o).into_cluster();
    cfg.idle_timeout = idle_timeout;
    cfg
}

fn picked(addr: SocketAddr, tls: Option<Arc<UpstreamTls>>, idle_timeout: Duration) -> Picked {
    Picked {
        cfg: Arc::new(cluster(None, idle_timeout)),
        eps: Default::default(),
        idx: usize::MAX,
        addr,
        tls,
        sni: None,
        probe: Default::default(),
    }
}

/// プールに置く接続と、その相手の端
fn conn() -> (UpIo, TcpStream) {
    let (ours, peer) = socketpair().unwrap();
    (UpIo::Plain(ours), peer)
}

/// `wait` の間に、相手の端から見て接続が閉じたか
async fn closes(peer: &TcpStream, wait: Duration) -> bool {
    match crate::runtime::timeout(wait, peer.read(Vec::with_capacity(16))).await {
        Ok((r, _)) => {
            assert_eq!(r.unwrap(), 0, "unexpected bytes");
            true
        }
        Err(_) => false,
    }
}

async fn eventually(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < WAIT, "{what}");
        sleep(Duration::from_millis(5)).await;
    }
}

fn unused_addr() -> SocketAddr {
    "192.0.2.80:443".parse().unwrap()
}

// ---------------------------------------------------------------------------
// TLS の HTTP/2 の上流
// ---------------------------------------------------------------------------

struct Upstream {
    addr: SocketAddr,
    /// 上流の証明書を信頼する、ALPN が h2 のクライアントの構成
    client: Arc<rustls::ClientConfig>,
    accepted: Arc<AtomicUsize>,
}

impl Upstream {
    /// どの要求にも 200 を返し、本文をそのまま返す
    fn echo() -> Self {
        let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(ck.signing_key.serialize_der());
        let provider = Arc::new(crate::tls_provider::provider::default_provider());
        let mut server = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![ck.cert.der().clone()], key.into())
            .unwrap();
        server.alpn_protocols = vec![b"h2".to_vec()];
        let server = Arc::new(server);
        let mut client = (*testing::upstream_tls(ck.cert.der().clone()).h2).clone();
        client.alpn_protocols = vec![b"h2".to_vec()];
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let n = accepted.clone();
        std::thread::spawn(move || {
            for s in l.incoming().take(8) {
                n.fetch_add(1, Ordering::SeqCst);
                let conn = rustls::ServerConnection::new(server.clone()).unwrap();
                let s = rustls::StreamOwned::new(conn, s.unwrap());
                // 相手が切れば読み書きの誤りで終わる
                std::thread::spawn(move || serve_echo(s));
            }
        });
        Upstream {
            addr,
            client: Arc::new(client),
            accepted,
        }
    }

    /// 新しい TLS の設定（中身は同じ）
    fn tls(&self) -> Arc<UpstreamTls> {
        testing::upstream_tls_with(self.client.clone())
    }

    fn accepted(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }
}

fn serve_echo(mut s: impl Read + Write) -> std::io::Result<()> {
    let enc = FrameEncoder::new(defaults::MAX_FRAME_SIZE);
    let dec = FrameDecoder::new(1 << 20);
    s.read_exact(&mut [0u8; 24])?;
    s.write_all(&enc.encode_settings(&[], false))?;
    loop {
        let mut h = [0u8; 9];
        s.read_exact(&mut h)?;
        let header = dec.decode_header(&h).unwrap();
        let mut payload = vec![0u8; header.length as usize];
        s.read_exact(&mut payload)?;
        let mut out = Vec::new();
        match dec.decode(&header, &payload).unwrap() {
            Frame::Settings { ack: false, .. } => out = enc.encode_settings_ack(),
            // 0x88 は静的表の `:status: 200`
            Frame::Headers { stream_id, .. } => {
                enc.encode_headers_into(&mut out, stream_id, &[0x88], false, true, None)
            }
            Frame::Data {
                stream_id,
                end_stream,
                data,
            } => enc.encode_data_into(&mut out, stream_id, &data, end_stream),
            _ => {}
        }
        s.write_all(&out)?;
    }
}

/// ストリームで `data` を送り、同じ物が返るのを確かめる
async fn stream_echo(st: &UpStream, data: &'static [u8]) {
    let tx = st.req_tx.as_ref().unwrap();
    assert!(tx.send(Bytes::from_static(data)).await.is_ok());
    loop {
        let r = crate::runtime::timeout(WAIT, st.resp_rx.recv()).await;
        match r.expect("no answer on the stream") {
            Some(UpResp::Head { status, .. }) => assert_eq!(status, 200),
            Some(UpResp::Data(b)) => return assert_eq!(b, data),
            other => panic!("the stream ended: {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// 鍵（B-1380・B-1381）
// ---------------------------------------------------------------------------

/// HTTP/1.1: 解放された設定で張った接続を、後に作った設定（同じ番地に置かれた物を含む）を選んだ要求へ渡さない
#[test]
fn b1380_h1_connection_stays_with_its_tls_config() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        let up = Upstream::echo();
        let addr = unused_addr();
        let old = up.tls();
        let at = Arc::as_ptr(&old);
        let (io, _peer) = conn();
        h1_put(&picked(addr, Some(old), LONG), io, 1);
        let mut held = Vec::new();
        for i in 0..256 {
            let p = picked(addr, Some(up.tls()), LONG);
            let same = Arc::as_ptr(p.tls.as_ref().unwrap()) == at;
            assert!(
                h1_take(&p).is_none(),
                "config {i} got a connection of a released config (same address: {same})"
            );
            held.push(p);
        }

        // 生きている 2 つの設定と平文も分ける。同じ設定・平文どうしは使い回す
        let (a, b) = (held.pop().unwrap(), held.pop().unwrap());
        let plain = picked(addr, None, LONG);
        for (of, others) in [(&a, [&b, &plain]), (&plain, [&a, &b])] {
            let (io, _peer) = conn();
            h1_put(of, io, 1);
            assert!(others.iter().all(|p| h1_take(p).is_none()));
            assert!(h1_take(of).is_some());
        }
    });
}

/// HTTP/2 の多重化の接続も同じ
#[test]
fn b1380_h2_connection_stays_with_its_tls_config() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        let up = Upstream::echo();
        let old = picked(up.addr, Some(up.tls()), LONG);
        let at = Arc::as_ptr(old.tls.as_ref().unwrap());
        let first = h2_mux(&old).await.unwrap();
        assert!(Rc::ptr_eq(&first, &h2_mux(&old).await.unwrap()));
        drop(old);
        // 解放された番地に置かれる設定を探す（見つからなければ、最後に作った物で確かめる）
        let mut held = vec![up.tls()];
        while Arc::as_ptr(held.last().unwrap()) != at && held.len() < 4096 {
            held.push(up.tls());
        }
        let new = held.pop().unwrap();
        eprintln!("b1380: same address: {}", Arc::as_ptr(&new) == at);
        let second = h2_mux(&picked(up.addr, Some(new), LONG)).await.unwrap();
        assert!(
            !Rc::ptr_eq(&first, &second),
            "a connection of a released config was served"
        );
        // 別の生きている設定
        let other = held.pop().unwrap_or_else(|| up.tls());
        let third = h2_mux(&picked(up.addr, Some(other), LONG)).await.unwrap();
        assert!(!Rc::ptr_eq(&first, &third) && !Rc::ptr_eq(&second, &third));
        eventually("three connections", || up.accepted() == 3).await;
    });
}

/// HBONE のトンネルだけの内部リスナーと、その宛先のクラスタ
struct Tunnels {
    up: Upstream,
    slot: Arc<ClusterSlot>,
}

impl Tunnels {
    fn new() -> Self {
        let slot = Arc::new(ClusterSlot::new("connect_originate"));
        publish_internal(Some(ChainAction::Tcp(Arc::new(TcpProxyCfg {
            stat_prefix: "t".into(),
            clusters: vec![(slot.clone(), 1)],
            total_weight: 1,
            idle_timeout: None,
            rbac: Vec::new(),
            access_logs: Vec::new(),
            tunnel: Some("%DOWNSTREAM_LOCAL_ADDRESS%".into()),
        }))));
        let t = Tunnels {
            up: Upstream::echo(),
            slot,
        };
        t.update();
        t
    }

    /// クラスタを、新しい TLS の設定に替える
    fn update(&self) {
        self.update_to(ClusterKind::OriginalDst);
    }

    fn update_to(&self, kind: ClusterKind) {
        let mut cfg = cluster(Some(self.up.tls()), SHORT);
        cfg.kind = kind;
        cfg.port_override = Some(self.up.addr.port());
        self.slot.cfg.store(Arc::new(Some(Arc::new(cfg))));
    }

    async fn try_open(&self) -> std::io::Result<TcpStream> {
        let dst = SocketAddr::new(self.up.addr.ip(), 80);
        connect_internal("main_internal", dst).await
    }

    async fn open(&self) -> TcpStream {
        self.try_open().await.unwrap()
    }
}

/// トンネルで `data` を送り、同じ物が返るのを確かめる
async fn tunnel_echo(t: &mut TcpStream, data: &'static [u8]) {
    t.write_all(Bytes::from_static(data)).await.0.unwrap();
    let r = crate::runtime::timeout(WAIT, t.read(Vec::with_capacity(64))).await;
    let (n, mut buf) = r.expect("no answer in the tunnel");
    buf.truncate(n.unwrap());
    assert_eq!(buf, data);
}

/// HBONE: 設定が替わった後のトンネルは新しい接続で張り、動いているトンネルは古い接続の上で続く
#[test]
#[serial_test::serial(trust_gen)]
fn b1381_tunnel_uses_a_connection_of_the_current_tls_config() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        let t = Tunnels::new();
        let mut first = t.open().await;
        tunnel_echo(&mut first, b"one").await;
        let mut second = t.open().await;
        tunnel_echo(&mut second, b"two").await;
        assert_eq!(t.up.accepted(), 1, "one config shares one connection");
        t.update();
        let mut third = t.open().await;
        tunnel_echo(&mut third, b"three").await;
        assert_eq!(t.up.accepted(), 2, "a new config opens a new connection");
        // 掃除が何回か走る間も、アイドルの期限を過ぎても、動いているトンネルは切れない
        sleep(SHORT * 5).await;
        for t in [&mut first, &mut second, &mut third] {
            tunnel_echo(t, b"still").await;
        }
    });
    publish_internal(None);
}

/// HBONE: エンドポイントを持つ種類のクラスタ（istiod の二重 HBONE の `inner_connect_originate` は STATIC）へのトンネルは、元の
/// 宛先へ直に繋がずに断り、警告は 1 回だけ出す。ORIGINAL_DST に替われば張る
#[test]
#[serial_test::serial(trust_gen)]
fn b1316_tunnel_to_a_cluster_with_endpoints_is_refused() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        let t = Tunnels::new();
        wire::take_told();
        for kind in [
            ClusterKind::Static,
            ClusterKind::StrictDns,
            ClusterKind::Eds,
        ] {
            t.update_to(kind);
            for _ in 0..2 {
                assert!(t.try_open().await.is_err(), "{kind:?}: a tunnel was opened");
            }
        }
        let told = wire::take_told();
        assert_eq!(told.len(), 1, "{told:?}");
        let line = told.first().unwrap();
        assert!(line.contains("cluster connect_originate"), "{line}");
        assert!(line.contains("not ORIGINAL_DST"), "{line}");
        t.update();
        tunnel_echo(&mut t.open().await, b"one").await;
        assert_eq!(t.up.accepted(), 1, "a refused tunnel connected");
    });
    publish_internal(None);
}

// ---------------------------------------------------------------------------
// 掃除（B-1384）
// ---------------------------------------------------------------------------

/// HTTP/1.1: 期限を過ぎたアイドルの接続は、同じ鍵を引く要求が来なくても閉じる。見回りは、プールが空になって終わった後も、
/// ランタイムごと落ちた後も、次の接続で始まる
#[test]
fn b1384_expired_h1_connection_is_closed_without_a_lookup() {
    if no_runtime() {
        return;
    }
    for round in 0..2 {
        crate::runtime::block_on(async move {
            let addr = SocketAddr::new(unused_addr().ip(), 8000 + round);
            for turn in 0..2 {
                let (io, peer) = conn();
                h1_put(&picked(addr, None, SHORT), io, 1);
                assert!(closes(&peer, WAIT).await, "round {round} turn {turn}");
            }
            // 期限の前の接続は残る（見回りが動いている間にランタイムごと落とす）
            let (io, peer) = conn();
            let p = picked(addr, None, LONG);
            h1_put(&p, io, 1);
            assert!(!closes(&peer, SHORT * 3).await, "round {round}: too early");
            assert!(h1_take(&p).is_some(), "round {round}");
        });
    }
}

/// もう引かれない HTTP/1.1 の接続が閉じるまでの上限: アイドルの期限 + 見回りの間隔（10 秒）。期限の前には閉じない
#[test]
fn b1384_idle_connections_close_within_the_timeout_and_one_sweep() {
    if no_runtime() {
        return;
    }
    assert_eq!(SWEEP_EVERY, Duration::from_secs(10));
    crate::runtime::block_on(async {
        let (io, peer) = conn();
        let before = Instant::now();
        h1_put(&picked(unused_addr(), None, LONG), io, 1);
        let after = Instant::now();
        assert!(sweep_pools(before + LONG - Duration::from_millis(1)));
        assert!(!closes(&peer, SHORT).await, "closed before the timeout");
        sweep_pools(after + LONG);
        assert!(closes(&peer, WAIT).await, "left open after the timeout");
    });
}

/// HTTP/1.1: TLS の設定が解放されたら、アイドルの期限を待たずに閉じる。設定が在る間は閉じない
#[test]
fn b1384_h1_connection_of_a_released_tls_config_is_closed() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        let up = Upstream::echo();
        let p = picked(unused_addr(), Some(up.tls()), LONG);
        let (io, peer) = conn();
        h1_put(&p, io, 1);
        assert!(!closes(&peer, SHORT * 3).await, "closed while in use");
        drop(p);
        assert!(closes(&peer, WAIT).await, "left open");
    });
}

/// HTTP/2: 終わった接続の控えは、引かれなくても消える
#[test]
fn b1384_ended_h2_connection_leaves_the_pool() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        let up = Upstream::echo();
        let mux = h2_mux(&picked(up.addr, Some(up.tls()), SHORT))
            .await
            .unwrap();
        let left = Rc::downgrade(&mux);
        drop(mux);
        eventually("the pool keeps an ended connection", || {
            left.upgrade().is_none()
        })
        .await;
    });
}

/// HTTP/2: 繋がらなかった宛先は鍵を残さない
#[test]
fn b1384_failed_h2_connection_leaves_no_key() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        // `bind(:0)` が配らないポート（B-1348）
        let addr = "127.0.0.1:1".parse().unwrap();
        let before = pool_keys();
        assert!(h2_mux(&picked(addr, None, LONG)).await.is_err());
        assert!(pool_keys() <= before, "a failed connection left a key");
    });
}

/// HTTP/2: 設定が解放されても、アイドルの期限を過ぎても、処理中のストリームは続く
#[test]
fn b1384_h2_stream_outlives_its_tls_config() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        let up = Upstream::echo();
        let mux = h2_mux(&picked(up.addr, Some(up.tls()), SHORT))
            .await
            .unwrap();
        let st = mux
            .open(b"POST", b"/", b"svc", std::iter::empty(), false)
            .unwrap();
        drop(mux);
        stream_echo(&st, b"before").await;
        sleep(SHORT * 5).await;
        stream_echo(&st, b"after").await;
    });
}

/// HBONE: 終わった接続の控えは、次のトンネルを張らなくても消える
#[test]
#[serial_test::serial(trust_gen)]
fn b1384_ended_hbone_connection_leaves_the_pool() {
    if no_runtime() {
        return;
    }
    crate::runtime::block_on(async {
        let t = Tunnels::new();
        let mut tunnel = t.open().await;
        tunnel_echo(&mut tunnel, b"one").await;
        assert_ne!(hbone::pooled(), 0);
        drop(tunnel);
        eventually("the pool keeps an ended connection", || {
            hbone::pooled() == 0
        })
        .await;
    });
    publish_internal(None);
}
