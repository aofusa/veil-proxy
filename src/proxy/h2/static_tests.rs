//! 静的配信（[`h2_sendfile`]）が要求のタスクから渡すものの試験（B-936）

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
    let run = || {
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
        #[cfg(feature = "wasm")]
        let wasm_modules = crate::wasm_plugin_config::WasmModules::default();
        let (tx, rx) = crate::stream_channel::channel::<H2RespMsg>(H2_RESP_CHANNEL_CAP);
        let notify = crate::stream_channel::Notify::new();
        {
            let mut task = Box::pin(h2_sendfile(
                &ctx,
                &root,
                true,
                None,
                b"/",
                &security,
                crate::static_response::no_compression(),
                None,
                Some(&content),
                crate::config::Precompressed::parse(precompressed).unwrap(),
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
        (status, headers, sent)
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
