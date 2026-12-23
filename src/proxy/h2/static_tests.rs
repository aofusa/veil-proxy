//! 静的配信（[`h2_sendfile`]）が要求のタスクから渡すものの試験（B-936・B-948）

use super::*;

/// 応答の本文の渡し方
#[derive(Debug, PartialEq)]
enum Sent {
    /// 見出しで終わり
    Nothing,
    /// 丸ごと読んだ本文
    Whole(Vec<u8>),
    /// 接続のループが塊で引き取る
    Pulled,
}

/// `/<name>` を求める。ランタイムの無い新しいスレッドで動かすので offload はその場で終わり、1 回の poll で、送り終えるか引き取りの
/// 許しを待つ所まで進む
fn get(
    slot: &std::sync::Arc<cache::RootSlot>,
    method: &'static str,
    name: &str,
    headers: &[(&'static str, &str)],
    precompressed: &[&str],
) -> (u16, Vec<(Bytes, Bytes)>, Sent) {
    let (status, headers, sent, _) =
        get_with(slot, method, name, headers, precompressed, Setup::default());
    (status, headers, sent)
}

/// 求め方
#[derive(Clone, Copy, Default)]
struct Setup {
    /// 丸ごと読む枠を使い切っておく
    exhausted: bool,
    /// その場の圧縮（gzip）のあるルート
    gzip: bool,
}

/// 1 つの応答のためにしたこと（最初の要求で埋まるスレッドごとの覚えを除くため、同じスレッドの 2 回目を数える）
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Cost {
    /// offload の回数
    #[cfg(feature = "cache")]
    hops: u64,
    /// 要求のタスクを作ってから止まるまでの確保の回数
    #[cfg(feature = "alloc-stats")]
    allocs: u64,
}

/// [`get`] の、求め方を選べて、費用も返す版
fn get_with(
    slot: &std::sync::Arc<cache::RootSlot>,
    method: &'static str,
    name: &str,
    headers: &[(&'static str, &str)],
    precompressed: &[&str],
    setup: Setup,
) -> (u16, Vec<(Bytes, Bytes)>, Sent, Cost) {
    let run_once = || {
        let root = cache::RootBinding::new(std::sync::Arc::clone(slot));
        let ctx = H2RequestCtx {
            method: Bytes::from_static(method.as_bytes()),
            path: Bytes::from(format!("/{name}")),
            authority: Bytes::new(),
            protocol: None,
            headers: headers
                .iter()
                .map(|(n, v)| crate::http2::hpack::HeaderField::new(n.as_bytes(), v.to_string()))
                .collect(),
            header_size: 0,
            header_count: headers.len(),
            body: Bytes::new(),
            #[cfg(feature = "wasm")]
            trailers: Vec::new(),
            client: std::rc::Rc::new(H2Client::new(
                "127.0.0.1",
                SocketAddr::from(([127, 0, 0, 1], 1)),
                -1,
            )),
            redirect_https: None,
            #[cfg(feature = "handler")]
            tls: false,
            start: crate::logging::request_start_instant(),
            route: None,
            denied: None,
        };
        let content = cache::StaticContentCacheRouteConfig {
            enabled: Some(false),
            ..Default::default()
        };
        let security = SecurityConfig::default();
        let compression = CompressionConfig {
            enabled: setup.gzip,
            preferred_encodings: vec!["gzip".into()],
            ..Default::default()
        };
        let precompressed = crate::config::Precompressed::parse(precompressed).unwrap();
        #[cfg(feature = "wasm")]
        let wasm_modules = crate::wasm_plugin_config::WasmModules::default();
        let (tx, rx) = crate::stream_channel::channel::<H2RespMsg>(H2_RESP_CHANNEL_CAP);
        let notify = crate::stream_channel::Notify::new();
        #[cfg(feature = "cache")]
        crate::runtime::offload::reset_offload_call_count();
        #[cfg(feature = "alloc-stats")]
        let allocs = crate::alloc_stats::allocs_here();
        {
            let mut task = Box::pin(h2_sendfile(
                &ctx,
                &root,
                true,
                None,
                b"/",
                &security,
                &compression,
                None,
                Some(&content),
                precompressed,
                #[cfg(feature = "wasm")]
                &wasm_modules,
                &tx,
                &notify,
            ));
            use std::future::Future;
            let waker = futures::task::noop_waker();
            let _ = task
                .as_mut()
                .poll(&mut std::task::Context::from_waker(&waker));
        }
        let cost = Cost {
            #[cfg(feature = "cache")]
            hops: crate::runtime::offload::offload_call_count(),
            #[cfg(feature = "alloc-stats")]
            allocs: crate::alloc_stats::allocs_here() - allocs,
        };
        let mut msgs = Vec::new();
        while let crate::stream_channel::TryRecv::Item(m) = rx.try_recv() {
            msgs.push(m);
        }
        let mut msgs = msgs.into_iter();
        let Some(H2RespMsg::Head {
            status,
            headers,
            end_stream,
        }) = msgs.next()
        else {
            panic!("the response starts with a head");
        };
        let sent = match msgs.next() {
            None => Sent::Nothing,
            Some(H2RespMsg::Body(b)) => Sent::Whole(b.to_vec()),
            Some(H2RespMsg::Pull(_)) => Sent::Pulled,
            Some(_) => panic!("unexpected message"),
        };
        assert_eq!(end_stream, sent == Sent::Nothing);
        (status, headers, sent, cost)
    };
    let run = || {
        let _held = setup.exhausted.then(cache::exhaust_worker_stream_budget);
        run_once();
        run_once()
    };
    std::thread::scope(|s| s.spawn(run).join().expect("test thread panicked"))
}

/// B-936: 64 KiB 超〜256 KiB のファイルを開くだけにした後でも、全体を返す応答は（塊の経路へ回さずに）丸ごと読んで送り、範囲は
/// 範囲だけを引き取りで送り、HEAD・304 は本文を持たない
#[test]
// 理由付き allow: テストのフィクスチャ作成（ホットパス外）
#[allow(clippy::disallowed_methods)]
fn b936_h2_whole_midsize_answers_are_read_in_one_go() {
    let dir = tempfile::tempdir().unwrap();
    let data: Vec<u8> = (0..100 * 1024u32).map(|i| (i % 251) as u8).collect();
    let br = vec![b'b'; 90 * 1024];
    for (name, content) in [("alone.js", &data), ("app.js", &data), ("app.js.br", &br)] {
        std::fs::write(dir.path().join(name), content).unwrap();
    }
    let slot = cache::RootSlot::opened_for_test(dir.path(), cache::RootKind::Dir);

    let (status, headers, sent) = get(&slot, "GET", "alone.js", &[], &[]);
    assert_eq!(status, 200);
    assert!(sent == Sent::Whole(data.clone()), "a plain GET");
    let etag = headers.iter().find(|(n, _)| &n[..] == b"etag").unwrap();
    let etag = std::str::from_utf8(&etag.1).unwrap();

    let check = |what: &str, got: (u16, Vec<(Bytes, Bytes)>, Sent), status, sent| {
        assert_eq!(got.0, status, "{what}");
        assert!(got.2 == sent, "{what}: the body was sent another way");
    };
    let br_ok = ("accept-encoding", "br");
    let r = get(&slot, "HEAD", "alone.js", &[], &[]);
    check("HEAD", r, 200, Sent::Nothing);
    let r = get(&slot, "GET", "alone.js", &[("if-none-match", etag)], &[]);
    check("a matching condition", r, 304, Sent::Nothing);
    let r = get(&slot, "GET", "alone.js", &[("if-none-match", "\"x\"")], &[]);
    check("no match", r, 200, Sent::Whole(data.clone()));
    let r = get(&slot, "GET", "alone.js", &[("range", "bytes=5-70000")], &[]);
    check("a range", r, 206, Sent::Pulled);
    let r = get(&slot, "GET", "alone.js", &[br_ok], &["br"]);
    check("no sibling", r, 200, Sent::Whole(data.clone()));
    let r = get(&slot, "GET", "app.js", &[br_ok], &["br"]);
    check("a sibling", r, 200, Sent::Whole(br.clone()));
    let r = get(&slot, "HEAD", "app.js", &[br_ok], &["br"]);
    check("HEAD of a sibling", r, 200, Sent::Nothing);
    let r = get(
        &slot,
        "GET",
        "app.js",
        &[br_ok, ("range", "bytes=0-9")],
        &["br"],
    );
    check("a range of a sibling", r, 206, Sent::Pulled);
}

/// ルートの下のディレクトリの名前（`/` で終わる）。Linux はワーカーの上で開ける長さを超えるので、カーネルのキャッシュの具合に
/// よらず、どの OS でも offload で開く（往復の回数が決まる）
fn offload_only_dir() -> String {
    if cfg!(target_os = "linux") {
        format!("{}/", "d".repeat(200)).repeat(6)
    } else {
        "d/".to_string()
    }
}

/// B-948: 事前圧縮のルートの 64 KiB 超〜256 KiB のファイルは、兄弟を探すのも、返すもの（兄弟か元のファイル）を読むのも、開くのと同じ
/// 1 回の仕事の中で済む。兄弟が無ければ、事前圧縮の無いルートと同じ費用になる
#[test]
// 理由付き allow: テストのフィクスチャ作成（ホットパス外）
#[allow(clippy::disallowed_methods)]
fn b948_h2_siblings_are_looked_up_in_the_same_job() {
    let tmp = tempfile::tempdir().unwrap();
    let data: Vec<u8> = (0..100 * 1024u32).map(|i| (i % 251) as u8).collect();
    let br = vec![b'b'; 90 * 1024];
    let small = vec![b's'; 3000];
    let slot = cache::RootSlot::opened_for_test(tmp.path(), cache::RootKind::Dir);
    let plain = Setup::default();
    let all: &[&str] = &["br", "gzip", "zstd"];
    let ae = |v| [("accept-encoding", v)];
    for dir in [String::new(), offload_only_dir()] {
        let www = tmp.path().join(&dir);
        std::fs::create_dir_all(&www).unwrap();
        for (name, content) in [
            ("alone.js", &data),
            ("app.js", &data),
            ("app.js.br", &br),
            ("lib.js", &data),
            ("lib.js.gz", &small),
        ] {
            std::fs::write(www.join(name), content).unwrap();
        }
        std::fs::create_dir_all(www.join("alone.js.zst")).unwrap();
        let ask = |name: &str, accept: &str, pre: &[&str], setup| {
            get_with(
                &slot,
                "GET",
                &format!("{dir}{name}"),
                &ae(accept),
                pre,
                setup,
            )
        };
        let encoding = |headers: &[(Bytes, Bytes)]| {
            let value = headers.iter().find(|(n, _)| &n[..] == b"content-encoding");
            value.map(|(_, v)| v.to_vec())
        };

        let (status, _, sent, base) = ask("alone.js", "br", &[], plain);
        assert!((status, sent) == (200, Sent::Whole(data.clone())));
        #[cfg(feature = "cache")]
        assert!(base.hops <= 1, "{base:?}");
        // 兄弟が無い（`.zst` はディレクトリなので使えない）・どの方式も受けない: 費用も同じ
        for (accept, pre) in [
            ("br", &["br"][..]),
            ("gzip, br, zstd", all),
            ("deflate", all),
        ] {
            let (status, headers, sent, cost) = ask("alone.js", accept, pre, plain);
            assert_eq!((status, encoding(&headers)), (200, None), "{accept}");
            assert!(headers.iter().any(|(n, _)| &n[..] == b"vary"), "{accept}");
            assert!(sent == Sent::Whole(data.clone()), "{accept}");
            // 名前がワーカーの上で開ける長さを超えると、開くたびに名前を写す領域を確保する。費用を比べるのは往復の回数だけ
            #[cfg(feature = "cache")]
            if !dir.is_empty() {
                assert_eq!((cost.hops, base.hops), (1, 1), "{accept}");
                continue;
            }
            // 往復の回数が違うのは、無い名前をカーネルが覚えないファイルシステム（tmpfs）で、確保を比べられない
            #[cfg(all(feature = "cache", feature = "alloc-stats"))]
            if cost.hops == base.hops {
                assert_eq!(cost, base, "{accept}");
            }
            let _ = (cost, base);
        }
        // 兄弟が有る: 帯の兄弟も小さい兄弟も、元のファイルを読まずに 1 回で
        for (name, accept, body) in [
            ("app.js", "gzip, br", &br),
            ("app.js", "gzip;q=0.5, br;q=0.1", &br),
            ("lib.js", "gzip, br", &small),
        ] {
            let (status, headers, sent, cost) = ask(name, accept, all, plain);
            let want: &[u8] = if name == "app.js" { b"br" } else { b"gzip" };
            assert_eq!((status, encoding(&headers).as_deref()), (200, Some(want)));
            assert!(sent == Sent::Whole(body.clone()), "{name}: {accept}");
            #[cfg(feature = "cache")]
            assert!(cost.hops <= 1, "{name}: {accept}: {cost:?}");
            let _ = cost;
        }
        // その場の圧縮の方をクライアントが好むなら、見つけた兄弟を使わない
        #[cfg(feature = "compression")]
        {
            let gzip = Setup {
                gzip: true,
                ..plain
            };
            let (status, headers, sent, _) = ask("app.js", "gzip, br;q=0.5", all, gzip);
            assert_eq!(status, 200);
            assert_eq!(encoding(&headers).as_deref(), Some(&b"gzip"[..]));
            assert!(matches!(sent, Sent::Whole(b) if b[..2] == [0x1f, 0x8b]));
        }
    }
}

/// 枠が尽きている間、64 KiB 超〜256 KiB のファイルは 503 でなく引き取りで送る（事前圧縮のルートの、兄弟の無い・帯の兄弟の有る
/// ファイルも）。64 KiB までの兄弟は枠を使わない
#[test]
// 理由付き allow: テストのフィクスチャ作成（ホットパス外）
#[allow(clippy::disallowed_methods)]
fn b948_h2_an_exhausted_budget_still_answers() {
    let dir = tempfile::tempdir().unwrap();
    let data = vec![b'd'; 100 * 1024];
    let br = vec![b'b'; 90 * 1024];
    let small = vec![b's'; 3000];
    for (name, content) in [
        ("alone.js", &data),
        ("app.js", &data),
        ("app.js.br", &br),
        ("lib.js", &data),
        ("lib.js.br", &small),
    ] {
        std::fs::write(dir.path().join(name), content).unwrap();
    }
    let slot = cache::RootSlot::opened_for_test(dir.path(), cache::RootKind::Dir);
    let exhausted = Setup {
        exhausted: true,
        ..Default::default()
    };
    let br_ok = [("accept-encoding", "br")];
    for (name, pre, length, sent) in [
        ("alone.js", &[][..], "102400", Sent::Pulled),
        ("alone.js", &["br"][..], "102400", Sent::Pulled),
        ("app.js", &["br"][..], "92160", Sent::Pulled),
        ("lib.js", &["br"][..], "3000", Sent::Whole(small.clone())),
    ] {
        let got = get_with(&slot, "GET", name, &br_ok, pre, exhausted);
        assert_eq!(got.0, 200, "{name} {pre:?}");
        let len = got.1.iter().find(|(n, _)| &n[..] == b"content-length");
        assert_eq!(&len.unwrap().1[..], length.as_bytes(), "{name} {pre:?}");
        assert!(
            got.2 == sent,
            "{name} {pre:?}: the body was sent another way"
        );
    }
}
