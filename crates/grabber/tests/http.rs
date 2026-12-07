use std::collections::HashMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use swoop_grabber::{Grabber, GrabberConfig, PageState, ProjectStatus};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
struct ResponseGate {
    started: CancellationToken,
    release: CancellationToken,
    disconnected: CancellationToken,
}
impl ResponseGate {
    fn new() -> Self {
        Self {
            started: CancellationToken::new(),
            release: CancellationToken::new(),
            disconnected: CancellationToken::new(),
        }
    }
}

#[derive(Clone)]
struct Reply {
    status: u16,
    mime: &'static str,
    body: Vec<u8>,
    location: Option<String>,
    slow: bool,
    gate: Option<ResponseGate>,
}
impl Reply {
    fn html(body: &str) -> Self {
        Self::data("text/html", body.as_bytes())
    }
    fn data(mime: &'static str, body: &[u8]) -> Self {
        Self {
            status: 200,
            mime,
            body: body.into(),
            location: None,
            slow: false,
            gate: None,
        }
    }
    fn redirect(url: String) -> Self {
        Self {
            status: 302,
            mime: "text/plain",
            body: vec![],
            location: Some(url),
            slow: false,
            gate: None,
        }
    }
}
struct Server {
    base: String,
    requests: Arc<Mutex<Vec<String>>>,
    /// Arrival time of each request path, in arrival order.
    arrivals: Arc<Mutex<Vec<(std::time::Instant, String)>>>,
    peak: Arc<AtomicUsize>,
    stop: CancellationToken,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}
async fn serve(routes: HashMap<String, Reply>) -> Server {
    serve_with(|_| routes).await
}
/// Routes may name the server's own base URL.
async fn serve_with(routes: impl FnOnce(&str) -> HashMap<String, Reply>) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut routes = routes(&base);
    routes.entry("/robots.txt".into()).or_insert(Reply {
        status: 404,
        ..Reply::data("text/plain", b"")
    });
    let requests = Arc::new(Mutex::new(Vec::new()));
    let arrivals = Arc::new(Mutex::new(Vec::new()));
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let stop = CancellationToken::new();
    let routes = Arc::new(routes);
    let (log, arrivals2, active2, peak2, stop2) = (
        requests.clone(),
        arrivals.clone(),
        active,
        peak.clone(),
        stop.clone(),
    );
    tokio::spawn(async move {
        loop {
            let accepted = tokio::select! { _ = stop2.cancelled() => break, result = listener.accept() => result };
            let Ok((mut socket, _)) = accepted else {
                break;
            };
            let (routes, log, arrivals, active, peak) = (
                routes.clone(),
                log.clone(),
                arrivals2.clone(),
                active2.clone(),
                peak2.clone(),
            );
            let connection_stop = stop2.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut block = [0; 1024];
                while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                    let Ok(read) = socket.read(&mut block).await else {
                        return;
                    };
                    if read == 0 || request.len() > 65536 {
                        return;
                    }
                    request.extend_from_slice(&block[..read]);
                }
                let request = String::from_utf8_lossy(&request).into_owned();
                let path = request
                    .lines()
                    .next()
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .to_string();
                log.lock().unwrap().push(request);
                arrivals
                    .lock()
                    .unwrap()
                    .push((std::time::Instant::now(), path.clone()));
                let reply = routes.get(&path).cloned().unwrap_or(Reply {
                    status: 404,
                    ..Reply::data("text/plain", b"missing")
                });
                let running = active.fetch_add(1, Ordering::AcqRel) + 1;
                peak.fetch_max(running, Ordering::AcqRel);
                let location = reply
                    .location
                    .as_ref()
                    .map(|url| format!("Location: {url}\r\n"))
                    .unwrap_or_default();
                let headers = format!(
                    "HTTP/1.1 {} Test\r\nContent-Type: {}\r\nContent-Length: {}\r\n{}Connection: close\r\n\r\n",
                    reply.status,
                    reply.mime,
                    reply.body.len(),
                    location
                );
                let _ = socket.write_all(headers.as_bytes()).await;
                let mut remaining = reply.body.as_slice();
                if let Some(gate) = reply.gate {
                    let prefix = remaining.len().min(128);
                    if socket.write_all(&remaining[..prefix]).await.is_err() {
                        active.fetch_sub(1, Ordering::AcqRel);
                        return;
                    }
                    remaining = &remaining[prefix..];
                    gate.started.cancel();
                    let mut byte = [0; 1];
                    let closed = tokio::select! {
                        _ = connection_stop.cancelled() => true,
                        _ = gate.release.cancelled() => false,
                        result = socket.read(&mut byte) => {
                            assert!(!matches!(result, Ok(1..)), "unexpected pipelined request");
                            gate.disconnected.cancel();
                            true
                        }
                    };
                    if closed {
                        active.fetch_sub(1, Ordering::AcqRel);
                        return;
                    }
                }
                for chunk in remaining.chunks(128) {
                    if reply.slow {
                        tokio::time::sleep(Duration::from_millis(15)).await;
                    }
                    if socket.write_all(chunk).await.is_err() {
                        break;
                    }
                }
                active.fetch_sub(1, Ordering::AcqRel);
            });
        }
    });
    Server {
        base,
        requests,
        arrivals,
        peak,
        stop,
    }
}
fn config(server: &Server, output: &std::path::Path) -> GrabberConfig {
    GrabberConfig {
        start_url: format!("{}/", server.base),
        output_dir: output.into(),
        ..GrabberConfig::default()
    }
}
fn paths(server: &Server) -> Vec<String> {
    server
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|req| {
            req.lines()
                .next()
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap()
                .to_string()
        })
        .collect()
}

fn attr(html: &str, selector: &str, attribute: &str) -> String {
    let mut value = None;
    lol_html::rewrite_str(
        html,
        lol_html::RewriteStrSettings::new().append_element_content_handler(lol_html::element!(
            selector,
            |element| {
                value = element.get_attribute(attribute);
                Ok(())
            }
        )),
    )
    .unwrap();
    html_escape::decode_html_entities(&value.unwrap()).into_owned()
}

#[tokio::test]
async fn captures_recursive_css_inline_styles_and_srcset_without_splitting_data_commas() {
    let outside = serve(HashMap::from([(
        "/external.png".into(),
        Reply::data("image/png", b"external"),
    )]))
    .await;
    let html = r##"<html><head><base href="/site/">
        <link rel="stylesheet" href="main.css?theme=1">
        <style>@import "inline.css"; .hero { background:url(hero.png?x=1&y=2#tile); mask:url(#local); a:url(data:image/png,a,b); }</style></head>
        <body><img srcset="data:image/svg+xml,%3Csvg%3E,a,b 1x, /hi.png?q=1,2 2x, missing.png 3x">
        <picture><source srcset="/wide.png 640w, /invalid.png 1x 2x"></picture>
        <div style="background:url(&quot;inline.png?x=1&amp;y=2#tile&quot;)"></div></body></html>"##;
    let main_css = format!(
        r##"@import "nested/a.css"; @import url("nested/a.css#again");
        .a {{background:url(../assets/bg.png?v=1#first)}} .b {{background:url(../assets/bg.png?v=2)}}
        .missing {{background:url(../missing.png)}} .outside {{background:url({}/external.png)}}
        /* url(comment.png) */ .string {{content:"url(string.png)"}}
        .escape {{background:url(../weird\(x\).png)}} @font-face {{src:url(../font.woff2)}}"##,
        outside.base
    );
    let mut routes = HashMap::from([
        ("/".into(), Reply::html(html)),
        ("/site/main.css?theme=1".into(), Reply::data("text/css", main_css.as_bytes())),
        ("/site/nested/a.css".into(), Reply::data("text/css", br##"@import "../main.css?theme=1"; @import "../../more.css"; .svg{mask:url(/assets/icon.svg#mask)} .data{background:url(data:image/png,a,b)} .blob{background:url(blob:opaque)}"##)),
        ("/more.css".into(), Reply::data("text/css", b"/*last*/ @media screen { .leaf{background:url(/leaf.png)} }")),
        ("/site/inline.css".into(), Reply::data("text/css", b".inline {background:url(/inline-leaf.png)}")),
    ]);
    for path in [
        "/site/hero.png?x=1&y=2",
        "/hi.png?q=1,2",
        "/wide.png",
        "/site/inline.png?x=1&y=2",
        "/assets/bg.png?v=1",
        "/assets/bg.png?v=2",
        "/weird(x).png",
        "/font.woff2",
        "/assets/icon.svg",
        "/leaf.png",
        "/inline-leaf.png",
    ] {
        routes.insert(
            path.into(),
            Reply::data("application/octet-stream", path.as_bytes()),
        );
    }
    let server = serve(routes).await;
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(&server, dir.path());
    cfg.max_depth = 0;
    let result = Grabber::create(cfg)
        .unwrap()
        .run(CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(result.downloaded(), 16, "{:?}", result.pages);
    assert_eq!(result.failed(), 2);
    assert!(result.pages.iter().all(|page| page.depth == 0));
    let requested = paths(&server);
    for path in [
        "/site/main.css?theme=1",
        "/site/nested/a.css",
        "/more.css",
        "/assets/bg.png?v=1",
        "/assets/bg.png?v=2",
    ] {
        assert_eq!(
            requested.iter().filter(|value| *value == path).count(),
            1,
            "{requested:?}"
        );
    }
    assert!(paths(&outside).is_empty());
    assert!(!requested.iter().any(|path| path.contains("comment.png")
        || path.contains("string.png")
        || path.contains("invalid.png")
        || path.contains("data:")
        || path.contains("blob:")));
    let mirror = result.mirror_dir.unwrap();
    let index = std::fs::read_to_string(result.entry_path.unwrap()).unwrap();
    let sheet = attr(&index, "link", "href");
    assert!(mirror.join(&sheet).is_file());
    let sheet = std::fs::read_to_string(mirror.join(sheet)).unwrap();
    assert!(sheet.contains(".png#first\""));
    assert!(sheet.contains(&format!("url(\"{}/missing.png\")", server.base)));
    assert!(sheet.contains(&format!("url(\"{}/external.png\")", outside.base)));
    assert!(!sheet.contains("../assets/"));
    let source = attr(&index, "img", "srcset");
    assert!(source.starts_with("data:image/svg+xml,%3Csvg%3E,a,b 1x, "));
    assert!(source.contains(&format!("{}/site/missing.png 3x", server.base)));
    let high = source
        .split(" 1x, ")
        .nth(1)
        .unwrap()
        .split(" 2x")
        .next()
        .unwrap();
    assert!(mirror.join(high).is_file());
    let wide = attr(&index, "source", "srcset");
    assert!(
        mirror
            .join(wide.split_whitespace().next().unwrap())
            .is_file()
    );
    assert!(wide.contains("/invalid.png 1x 2x"));
    assert!(index.contains("mask:url(#local)"));
    assert!(index.contains("url(data:image/png,a,b)"));
    assert!(attr(&index, "div", "style").contains(".png#tile\""));
    let nested = std::fs::read_dir(&mirror)
        .unwrap()
        .filter_map(|entry| {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|ext| ext == "css") {
                std::fs::read_to_string(path).ok()
            } else {
                None
            }
        })
        .find(|text| text.contains(".blob"))
        .unwrap();
    assert!(nested.contains("url(blob:opaque)"));
    assert!(nested.contains("url(data:image/png,a,b)"));
    assert!(nested.contains(".svg#mask\""));
    assert!(nested.contains(".css\""));
}

#[tokio::test]
async fn css_resume_uses_saved_stylesheets_and_enforces_robots_extension_and_origin_rules() {
    let outside = serve(HashMap::new()).await;
    let server = serve(HashMap::from([
        ("/robots.txt".into(), Reply::data("text/plain", b"User-agent: *\nDisallow: /blocked.png\n")),
        ("/".into(), Reply::html(r#"<link rel=stylesheet href=/main.css>"#)),
        ("/main.css".into(), Reply::data("text/css", format!(r#"@import "/nested.css"; .ok{{background:url(/ok.png)}} .blocked{{background:url(/blocked.png)}} .font{{src:url(/skip.woff)}} .outside{{background:url({}/external.png)}}"#, outside.base).as_bytes())),
        ("/nested.css".into(), Reply::data("text/css", b"@import '/main.css'; .last{background:url(/last.png)}")),
        ("/ok.png".into(), Reply::data("image/png", b"ok")),
        ("/last.png".into(), Reply::data("image/png", b"last")),
    ])).await;
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(&server, dir.path());
    cfg.max_pages = 2;
    cfg.resource_extensions = vec!["css".into(), "png".into()];
    let first = Grabber::create(cfg)
        .unwrap()
        .run(CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(first.downloaded(), 2);
    assert_eq!(first.status, ProjectStatus::Limited);
    let mut resumed = Grabber::open(dir.path()).unwrap();
    let mut cfg = resumed.snapshot().config;
    cfg.max_pages = 20;
    resumed.update_config(cfg).unwrap();
    let result = resumed.run(CancellationToken::new()).await.unwrap();
    assert_eq!(result.downloaded(), 5);
    assert_eq!(result.status, ProjectStatus::Complete);
    assert!(
        result
            .pages
            .iter()
            .any(|page| page.url.ends_with("/blocked.png")
                && matches!(page.state, PageState::Skipped(_)))
    );
    let requested = paths(&server);
    for path in ["/", "/main.css", "/nested.css", "/ok.png", "/last.png"] {
        assert_eq!(
            requested.iter().filter(|value| *value == path).count(),
            1,
            "{requested:?}"
        );
    }
    assert!(!requested.contains(&"/skip.woff".into()));
    assert!(!requested.contains(&"/blocked.png".into()));
    assert!(paths(&outside).is_empty());
}

#[tokio::test]
async fn undeclared_stylesheets_inherit_the_referring_encoding() {
    let gbk = |text: &str| encoding_rs::GBK.encode(text).0.into_owned();
    let server = serve(HashMap::from([
        (
            "/".into(),
            Reply::data(
                "text/html; charset=gbk",
                &gbk(r#"<link rel="stylesheet" href="/site.css"><p>中文</p>"#),
            ),
        ),
        (
            "/site.css".into(),
            Reply::data(
                "text/css",
                &gbk("@import '/nested.css'; /* 站点 */ .a{background:url('/a.png')}"),
            ),
        ),
        (
            "/nested.css".into(),
            Reply::data("text/css", &gbk("/* 嵌套 */ .b{color:red}")),
        ),
        ("/a.png".into(), Reply::data("image/png", b"a")),
    ]))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let result = Grabber::create(config(&server, dir.path()))
        .unwrap()
        .run(CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(result.failed(), 0, "{:?}", result.pages);
    assert_eq!(result.downloaded(), 4);
    let css = std::fs::read_dir(result.mirror_dir.unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "css"))
        .map(|path| std::fs::read_to_string(path).unwrap())
        .collect::<Vec<_>>();
    assert!(css.iter().any(|text| text.contains("站点")), "{css:?}");
    assert!(css.iter().any(|text| text.contains("嵌套")), "{css:?}");
}

#[tokio::test]
async fn declared_legacy_encodings_produce_utf8_mirrors_and_survive_resume() {
    let html = r#"<meta charset="utf-8"><title>中文页面</title><img src="/图.png"><a href="/meta">café</a><a href="/bad">bad</a><link rel="stylesheet" href="/legacy.css">"#;
    let (html, _, errors) = encoding_rs::GBK.encode(html);
    assert!(!errors);
    let server = serve(HashMap::from([
        ("/".into(), Reply::data("text/html; charset=\"gbk\"", &html)),
        ("/meta".into(), Reply::data("text/html", b"<meta http-equiv=Content-Type content='text/html; charset=windows-1252'><p>caf\xe9</p><img src=/caf\xe9.png>")),
        ("/legacy.css".into(), Reply::data("text/css", b"@charset \"windows-1252\"; /*caf\xe9*/ .a{background:url('/caf\xe9.png')}")),
        ("/bad".into(), Reply::data("text/html; charset=utf-8", b"broken\xff")),
        ("/%E5%9B%BE.png".into(), Reply::data("image/png", b"cn")),
        ("/caf%C3%A9.png".into(), Reply::data("image/png", b"cafe")),
    ])).await;
    let dir = tempfile::tempdir().unwrap();
    let first = Grabber::create(config(&server, dir.path()))
        .unwrap()
        .run(CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(first.downloaded(), 5, "{:?}", first.pages);
    assert_eq!(first.failed(), 1);
    let index = std::fs::read(first.entry_path.as_ref().unwrap()).unwrap();
    assert!(index.starts_with(b"\xef\xbb\xbf"));
    let index = String::from_utf8(index).unwrap();
    assert!(index.contains("中文页面"));
    assert!(index.contains(&format!("{}/bad", server.base)));
    let mirror = first.mirror_dir.as_ref().unwrap();
    let css = std::fs::read(mirror.join(attr(&index, "link", "href"))).unwrap();
    assert!(css.starts_with(b"\xef\xbb\xbf"));
    assert!(String::from_utf8(css).unwrap().contains("café"));
    assert!(
        first
            .pages
            .iter()
            .find(|page| page.url == format!("{}/", server.base))
            .unwrap()
            .encoding
            .as_deref()
            == Some("GBK")
    );
    let old_bytes = first.received_bytes;
    let result = Grabber::open(dir.path())
        .unwrap()
        .run(CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(result.downloaded(), 5);
    assert!(result.received_bytes >= old_bytes);
    for path in [
        "/",
        "/meta",
        "/legacy.css",
        "/%E5%9B%BE.png",
        "/caf%C3%A9.png",
    ] {
        assert_eq!(
            paths(&server).iter().filter(|value| *value == path).count(),
            1
        );
    }
}

#[tokio::test]
async fn captures_cycles_resources_queries_and_rewrites_only_successful_files() {
    let server = serve(HashMap::from([
        ("/".into(), Reply::html(r#"<html><head><base href="/docs/"></head><body><a href="a.html#part">A</a><a href="../query?v=1&amp;x=2">Q1</a><a href="../query?v=2">Q2</a><img src="../img.png"><img src="../missing.png"><form action="/submit"><input name="x"></form><script src="../code.js"></script></body></html>"#)),
        ("/docs/a.html".into(), Reply::html(r#"<a href="../">loop</a><a href="deep.html">deep</a>"#)),
        ("/docs/deep.html".into(), Reply::html("deep")),
        ("/query?v=1&x=2".into(), Reply::html("one")),
        ("/query?v=2".into(), Reply::html("two")),
        ("/img.png".into(), Reply::data("image/png", b"image bytes")),
        ("/code.js".into(), Reply::data("application/javascript", b"fetch('/never-run')")),
    ])).await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("existing.txt"), b"original").unwrap();
    let mut cfg = config(&server, dir.path());
    cfg.max_depth = 1;
    let mut grabber = Grabber::create(cfg).unwrap();
    let result = grabber.run(CancellationToken::new()).await.unwrap();
    assert_eq!(
        result.downloaded(),
        6,
        "pages={:?}; paths={:?}",
        result.pages,
        paths(&server)
    );
    assert_eq!(result.failed(), 1);
    let requests = paths(&server);
    assert_eq!(requests.iter().filter(|path| *path == "/").count(), 1);
    assert!(!requests.contains(&"/docs/deep.html".into()));
    assert!(!requests.contains(&"/submit".into()));
    assert!(!requests.contains(&"/never-run".into()));
    assert!(requests.contains(&"/query?v=1&x=2".into()));
    let mirror = std::fs::read_to_string(result.entry_path.unwrap()).unwrap();
    assert!(!mirror.contains("<base"));
    assert!(mirror.contains(&format!("{}/missing.png", server.base)));
    assert!(!mirror.contains("../img.png"));
    assert!(mirror.contains(".html#part"));
    assert_eq!(
        std::fs::read(dir.path().join("existing.txt")).unwrap(),
        b"original"
    );
    let html_files = std::fs::read_dir(result.mirror_dir.unwrap())
        .unwrap()
        .filter_map(|file| file.ok())
        .filter(|file| file.path().extension().is_some_and(|ext| ext == "html"))
        .count();
    assert_eq!(html_files, 4);
    for request in server.requests.lock().unwrap().iter() {
        assert!(request.starts_with("GET "));
        assert!(!request.to_lowercase().contains("\r\ncookie:"));
        assert!(!request.to_lowercase().contains("\r\nauthorization:"));
    }
}

#[tokio::test]
async fn external_redirects_robots_and_resource_filters_are_enforced_before_network() {
    let outside = serve(HashMap::from([(
        "/secret".into(),
        Reply::html("must not fetch"),
    )]))
    .await;
    let server = serve(HashMap::from([
        ("/robots.txt".into(), Reply::data("text/plain", b"User-agent: *\nDisallow: /blocked\nAllow: /blocked-ok\n")),
        ("/".into(), Reply::html(&format!(r#"<a href="/blocked">blocked</a><a href="/jump">jump</a><a href="{}/secret">outside</a><img src="/a.png"><img src="/a.jpg">"#, outside.base))),
        ("/jump".into(), Reply::redirect(format!("{}/secret", outside.base))),
        ("/blocked".into(), Reply::html("not allowed")),
        ("/a.png".into(), Reply::data("image/png", b"png")),
        ("/a.jpg".into(), Reply::data("image/jpeg", b"jpg")),
    ])).await;
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(&server, dir.path());
    cfg.resource_extensions = vec!["png".into()];
    let result = Grabber::create(cfg)
        .unwrap()
        .run(CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(result.downloaded(), 2);
    assert!(
        result
            .pages
            .iter()
            .any(|page| page.url.ends_with("/blocked")
                && matches!(page.state, PageState::Skipped(_)))
    );
    assert!(!paths(&server).contains(&"/blocked".into()));
    assert!(!paths(&server).contains(&"/a.jpg".into()));
    assert!(paths(&outside).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_is_prompt_and_restart_reuses_verified_completed_objects() {
    let gate = ResponseGate::new();
    let mut slow = Reply::data("application/octet-stream", &[7; 4096]);
    slow.gate = Some(gate.clone());
    let server = serve(HashMap::from([
        ("/".into(), Reply::html(r#"<a href="/slow.bin">slow</a>"#)),
        ("/slow.bin".into(), slow),
    ]))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut grabber = Grabber::create(config(&server, dir.path())).unwrap();
    let cancel = CancellationToken::new();
    let signal = cancel.clone();
    let setup_started = std::time::Instant::now();
    let running = tokio::spawn(async move { grabber.run(cancel).await });
    // 先确认根页面已保存且慢响应已发出首块；不把初始化和 fsync 算进网络取消期限。
    tokio::time::timeout(Duration::from_secs(10), gate.started.cancelled())
        .await
        .expect("slow response did not start");
    let setup_elapsed = setup_started.elapsed();
    let cancel_started = std::time::Instant::now();
    signal.cancel();
    // 响应余下部分被 gate 永久阻塞，只有真正放弃请求才会断开，不能自然完成而假绿。
    tokio::time::timeout(Duration::from_millis(600), gate.disconnected.cancelled())
        .await
        .expect("cancel did not close the active HTTP response within 600 ms");
    let transport_elapsed = cancel_started.elapsed();
    // 取消仍需保存可恢复快照；让文件落盘有独立的有限期限。
    let result = tokio::time::timeout(Duration::from_secs(10), running)
        .await
        .expect("cancelled project did not finish saving its snapshot")
        .unwrap()
        .unwrap();
    eprintln!(
        "cancel phases: setup={setup_elapsed:?}, transport={transport_elapsed:?}, persisted={:?}",
        cancel_started.elapsed()
    );
    assert_eq!(result.status, ProjectStatus::Cancelled);
    assert_eq!(result.downloaded(), 1);
    assert!(
        result
            .pages
            .iter()
            .any(|page| page.state == PageState::Pending)
    );
    let first_mirror = result.entry_path.unwrap();
    let old_bytes = std::fs::read(&first_mirror).unwrap();
    // 部分落盘的最后快照不会破坏前一个完整快照。
    std::fs::write(
        dir.path()
            .join(".swoop-grabber/state-00000000009999999999.json"),
        b"{partial",
    )
    .unwrap();
    gate.release.cancel();
    let mut resumed = Grabber::open(dir.path()).unwrap();
    let done = resumed.run(CancellationToken::new()).await.unwrap();
    assert_eq!(done.downloaded(), 2);
    assert_eq!(done.status, ProjectStatus::Complete);
    assert_eq!(paths(&server).iter().filter(|path| *path == "/").count(), 1);
    assert_ne!(done.entry_path.as_ref().unwrap(), &first_mirror);
    assert_eq!(std::fs::read(first_mirror).unwrap(), old_bytes);
}

fn mirror_dirs(root: &std::path::Path) -> usize {
    std::fs::read_dir(root)
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("mirror-")
        })
        .count()
}

#[tokio::test]
async fn mirror_names_follow_content_type_and_unchanged_runs_keep_the_mirror() {
    let server = serve(HashMap::from([
        (
            "/".into(),
            Reply::html(
                r#"<link rel="stylesheet" href="/style.php"><script src="/app"></script>
                <img src="/pic.php?id=1"><a href="/file.dat">file</a>"#,
            ),
        ),
        ("/style.php".into(), Reply::data("text/css", b"body{color:red}")),
        ("/app".into(), Reply::data("application/javascript", b"1")),
        ("/pic.php?id=1".into(), Reply::data("image/png", b"png")),
        ("/file.dat".into(), Reply::data("application/octet-stream", b"x")),
    ]))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut grabber = Grabber::create(config(&server, dir.path())).unwrap();
    let first = grabber.run(CancellationToken::new()).await.unwrap();
    assert_eq!(first.downloaded(), 5);
    let mirror = first.mirror_dir.clone().unwrap();
    let index = std::fs::read_to_string(first.entry_path.as_ref().unwrap()).unwrap();
    // file:// pages take the resource type from the extension, not the URL.
    assert!(attr(&index, "link", "href").ends_with(".css"));
    assert!(attr(&index, "script", "src").ends_with(".js"));
    assert!(attr(&index, "img", "src").ends_with(".png"));
    // Generic types keep the URL extension.
    assert!(attr(&index, "a", "href").ends_with(".dat"));
    assert!(mirror.join(attr(&index, "link", "href")).is_file());

    let requests = paths(&server).len();
    let second = Grabber::open(dir.path())
        .unwrap()
        .run(CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(paths(&server).len(), requests);
    assert_eq!(second.mirror_dir.as_ref(), Some(&mirror));
    assert_eq!(second.entry_path, first.entry_path);
    assert_eq!(mirror_dirs(dir.path()), 1);

    // A mirror removed by the user is written again.
    std::fs::remove_dir_all(&mirror).unwrap();
    let third = Grabber::open(dir.path())
        .unwrap()
        .run(CancellationToken::new())
        .await
        .unwrap();
    let regenerated = third.mirror_dir.unwrap();
    assert_ne!(regenerated, mirror);
    assert!(third.entry_path.unwrap().is_file());
    assert_eq!(mirror_dirs(dir.path()), 1);

    // Options that only steer discovery keep the mirror when no entry changes.
    let mut options = Grabber::open(dir.path()).unwrap();
    let mut changed = options.snapshot().config;
    changed.capture.sitemaps = true;
    changed.capture.lazy_images = false;
    options.update_config(changed).unwrap();
    let kept =options.run(CancellationToken::new()).await.unwrap();
    assert_eq!(kept.downloaded(), 5);
    assert_eq!(kept.mirror_dir.as_ref(), Some(&regenerated));
    assert_eq!(mirror_dirs(dir.path()), 1);

    // Changed mirror options produce a new generation.
    let mut changed = options.snapshot().config;
    changed.capture.strip_scripts_from_mirror = true;
    options.update_config(changed).unwrap();
    let fourth = options.run(CancellationToken::new()).await.unwrap();
    assert_ne!(fourth.mirror_dir.as_ref(), Some(&regenerated));
    assert_eq!(mirror_dirs(dir.path()), 2);
}

#[tokio::test]
async fn page_and_byte_limits_bound_work_with_parallel_responses() {
    let index = (0..12)
        .map(|number| format!(r#"<img src="/{number}.bin">"#))
        .collect::<String>();
    let mut routes = HashMap::from([("/".into(), Reply::html(&index))]);
    for number in 0..12 {
        let mut reply = Reply::data("application/octet-stream", &[1; 2048]);
        reply.slow = true;
        routes.insert(format!("/{number}.bin"), reply);
    }
    let server = serve(routes).await;
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(&server, dir.path());
    cfg.max_pages = 5;
    cfg.concurrency = 2;
    cfg.max_total_bytes = 1800;
    let result = Grabber::create(cfg)
        .unwrap()
        .run(CancellationToken::new())
        .await
        .unwrap();
    assert!(result.pages.len() <= 5);
    assert!(result.received_bytes <= 1800);
    assert_eq!(result.status, ProjectStatus::Limited);
    assert!(server.peak.load(Ordering::Acquire) <= 2);
    assert!(
        result
            .pages
            .iter()
            .any(|page| page.state == PageState::Pending)
    );
}

#[tokio::test]
async fn hostile_paths_and_existing_project_are_never_overwritten() {
    let server = serve(HashMap::from([
        (
            "/".into(),
            Reply::html(r#"<img src="/../../outside.png?x=1"><img src="/outside.png?x=2">"#),
        ),
        ("/outside.png?x=1".into(), Reply::data("image/png", b"one")),
        ("/outside.png?x=2".into(), Reply::data("image/png", b"two")),
    ]))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(&server, dir.path());
    let mut grabber = Grabber::create(cfg.clone()).unwrap();
    assert!(Grabber::create(cfg).is_err());
    let result = grabber.run(CancellationToken::new()).await.unwrap();
    let mirror = result.mirror_dir.unwrap();
    let files = std::fs::read_dir(&mirror)
        .unwrap()
        .map(|file| file.unwrap().path())
        .collect::<Vec<_>>();
    assert_eq!(files.len(), 3);
    assert!(
        files
            .iter()
            .all(|file| file.parent() == Some(mirror.as_path()))
    );
    assert!(!dir.path().join("outside.png").exists());
}

#[tokio::test]
async fn raising_page_limit_rebuilds_frontier_without_redownloading_successes() {
    let server = serve(HashMap::from([
        (
            "/".into(),
            Reply::html(r#"<a href="/a">a</a><a href="/b">b</a>"#),
        ),
        ("/a".into(), Reply::html("a")),
        ("/b".into(), Reply::html("b")),
    ]))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(&server, dir.path());
    cfg.max_pages = 2;
    let mut grabber = Grabber::create(cfg).unwrap();
    let first = grabber.run(CancellationToken::new()).await.unwrap();
    assert_eq!(first.status, ProjectStatus::Limited);
    assert_eq!(first.downloaded(), 2);
    let mut resumed = Grabber::open(dir.path()).unwrap();
    let mut next = resumed.snapshot().config;
    next.max_pages = 3;
    resumed.update_config(next).unwrap();
    let second = resumed.run(CancellationToken::new()).await.unwrap();
    assert_eq!(second.status, ProjectStatus::Complete);
    assert_eq!(second.downloaded(), 3);
    assert_eq!(paths(&server).iter().filter(|path| *path == "/").count(), 1);
    assert_eq!(
        paths(&server).iter().filter(|path| *path == "/a").count(),
        1
    );
}

#[tokio::test]
async fn concurrent_project_instances_fail_without_overwriting_state() {
    let mut slow = Reply::html(&"x".repeat(4096));
    slow.slow = true;
    let server = serve(HashMap::from([("/".into(), slow)])).await;
    let dir = tempfile::tempdir().unwrap();
    let mut first = Grabber::create(config(&server, dir.path())).unwrap();
    let mut updates = first.subscribe();
    let stop = CancellationToken::new();
    let signal = stop.clone();
    let running = tokio::spawn(async move { first.run(signal).await });
    updates.changed().await.unwrap();
    let mut second = Grabber::open(dir.path()).unwrap();
    let error = second.run(CancellationToken::new()).await.unwrap_err();
    assert!(error.to_string().contains("独占锁"));
    stop.cancel();
    running.await.unwrap().unwrap();
    // 锁随 run 返回释放，项目仍可恢复。
    assert!(second.run(CancellationToken::new()).await.is_ok());
}

#[tokio::test]
async fn captures_svg_manifest_media_lazy_images_and_css_image_set() {
    let mut routes = HashMap::from([
        ("/".into(), Reply::html(r##"<html><head><link rel="manifest" href="/app.json"><style>.photo{background:image-set("/one.png" 1x, "/two.png" 2x type("image/png"))}</style></head><body background="/background.png">
        <svg><use href="/sprite.svg#logo"/><use xlink:href="#local"/></svg>
        <video src="/clip.mp4" poster="/poster.png"><track src="/captions.vtt"></video>
        <audio><source src="/sound.ogg"></audio><object data="/manual.pdf"></object><embed src="/embedded.pdf">
        <input type="image" src="/submit.png"><img data-src="/lazy.png" data-original="/original.png" data-srcset="/lazy2.png 2x">
        </body></html>"##)),
        ("/sprite.svg".into(), Reply::data("image/svg+xml", br##"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink"><image xlink:href="/nested.png"/><use href="#local"/><image href="/other.png"/><style>.s{fill:url(/texture.svg#fill)}</style></svg>"##)),
        ("/texture.svg".into(), Reply::data("image/svg+xml", b"<svg><defs><pattern id=\"fill\"/></defs></svg>")),
        ("/app.json".into(), Reply::data("application/json", br#"{"name":"offline","start_url":"/home","scope":"/","icons":[{"src":"/icon.png"}],"screenshots":[{"src":"/screen.png"}],"shortcuts":[{"url":"/shortcut","icons":[{"src":"/shortcut.png"}]}],"unrecognized":"/must-not-fetch"}"#)),
        ("/home".into(), Reply::html("<p>home")),
        ("/shortcut".into(), Reply::html("<p>shortcut")),
    ]);
    for path in [
        "/one.png",
        "/two.png",
        "/background.png",
        "/clip.mp4",
        "/poster.png",
        "/captions.vtt",
        "/sound.ogg",
        "/manual.pdf",
        "/embedded.pdf",
        "/submit.png",
        "/lazy.png",
        "/original.png",
        "/lazy2.png",
        "/nested.png",
        "/other.png",
        "/icon.png",
        "/screen.png",
        "/shortcut.png",
    ] {
        routes.insert(
            path.into(),
            Reply::data("application/octet-stream", path.as_bytes()),
        );
    }
    let server = serve(routes).await;
    let root = tempfile::tempdir().unwrap();
    let mut project = Grabber::create(config(&server, root.path())).unwrap();
    let snapshot = project.run(CancellationToken::new()).await.unwrap();
    assert_eq!(snapshot.failed(), 0, "{:?}", snapshot.pages);
    assert_eq!(snapshot.downloaded(), 24);
    let mirror = snapshot.mirror_dir.as_ref().unwrap();
    let index = std::fs::read_to_string(snapshot.entry_path.as_ref().unwrap()).unwrap();
    assert!(!index.contains("image/png\".png"));
    let svg_path = attr(&index, "use[href]", "href");
    let svg = std::fs::read_to_string(mirror.join(svg_path.split('#').next().unwrap())).unwrap();
    let nested = attr(&svg, "image[xlink\\:href]", "xlink:href");
    assert_eq!(std::fs::read(mirror.join(nested)).unwrap(), b"/nested.png");
    assert!(svg.contains("href=\"#local\""));
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(mirror.join(attr(&index, "link", "href"))).unwrap())
            .unwrap();
    assert_eq!(
        std::fs::read(mirror.join(manifest["icons"][0]["src"].as_str().unwrap())).unwrap(),
        b"/icon.png"
    );
    assert!(
        mirror
            .join(manifest["start_url"].as_str().unwrap())
            .exists()
    );
    assert_eq!(
        manifest["scope"].as_str().unwrap(),
        format!("{}/", server.base)
    );
    assert!(
        !paths(&server)
            .iter()
            .any(|path| path.contains("must-not-fetch") || path == "/image/png")
    );
    let count = paths(&server).len();
    let mut recovered = Grabber::open(root.path()).unwrap();
    let again = recovered.run(CancellationToken::new()).await.unwrap();
    assert_eq!(again.downloaded(), snapshot.downloaded());
    assert_eq!(
        paths(&server).len(),
        count,
        "successful resources should be reused"
    );
}

#[tokio::test]
async fn resource_switches_and_url_exclusions_apply_to_discovery_and_redirects() {
    let server = serve(HashMap::from([
        ("/".into(), Reply::html(r#"<script src="/app.js"></script><script>inline()</script><link rel="modulepreload" href="/module.js"><link rel="preload" as="video" href="/preload.mp4"><link rel="manifest" href="/app.webmanifest"><video src="/clip.mp4" poster="/poster.png"></video><iframe src="/frame"></iframe><img data-src="/lazy.png"><img src="/allowed.png"><a href="/skip/direct">excluded</a><a href="/redirect">redirect</a>"#)),
        ("/allowed.png".into(), Reply::data("image/png", b"image")),
        ("/redirect".into(), Reply::redirect("/skip/secret".into())),
        ("/skip/secret".into(), Reply::html("never fetched")),
    ])).await;
    let root = tempfile::tempdir().unwrap();
    let mut cfg = config(&server, root.path());
    cfg.capture = swoop_grabber::CaptureOptions {
        scripts: false,
        media: false,
        embedded_documents: false,
        manifests: false,
        lazy_images: false,
        strip_scripts_from_mirror: true,
        sitemaps: false,
    };
    cfg.excluded_url_patterns = vec!["/skip/*".into()];
    let mut project = Grabber::create(cfg).unwrap();
    let snapshot = project.run(CancellationToken::new()).await.unwrap();
    assert_eq!(snapshot.downloaded(), 2);
    assert!(
        snapshot
            .pages
            .iter()
            .any(|page| page.url.ends_with("/redirect")
                && matches!(page.state, PageState::Skipped(_)))
    );
    let fetched = paths(&server);
    assert!(
        fetched
            .iter()
            .all(|path| ["/", "/robots.txt", "/allowed.png", "/redirect"].contains(&path.as_str())),
        "{fetched:?}"
    );
    let index = std::fs::read_to_string(snapshot.entry_path.unwrap()).unwrap();
    assert!(!index.contains("<script"));
    assert!(
        index.contains(&format!("{}/clip.mp4", server.base)),
        "skipped resource must retain absolute fallback"
    );
    let saved = Grabber::open(root.path()).unwrap().snapshot().config;
    assert!(!saved.capture.media);
    assert_eq!(saved.excluded_url_patterns, ["/skip/*"]);
}

#[tokio::test]
async fn rendered_dom_snapshot_discovers_generated_nodes_and_survives_restart() {
    let server = serve(HashMap::from([
        (
            "/".into(),
            Reply::html("<div id=app></div><script>/* builds nodes in browser */</script>"),
        ),
        (
            "/generated.png".into(),
            Reply::data("image/png", b"generated-image"),
        ),
        ("/generated-page".into(), Reply::html("<p>generated page")),
    ]))
    .await;
    let root = tempfile::tempdir().unwrap();
    let mut project = Grabber::create(config(&server, root.path())).unwrap();
    let initial = project.run(CancellationToken::new()).await.unwrap();
    assert_eq!(initial.downloaded(), 1);
    let first_mirror = initial.entry_path.unwrap();
    let dom = "<div id=app><img src='/generated.png'><a href='/generated-page'>rendered</a></div>";
    project
        .import_rendered_html(&format!("{}/", server.base), dom)
        .unwrap();
    let imported = project.snapshot();
    assert_eq!(
        imported.pages[0].source,
        swoop_grabber::PageSource::RenderedSnapshot
    );
    assert!(imported.entry_path.is_none());
    let bytes = imported.received_bytes;
    project
        .import_rendered_html(&format!("{}/", server.base), dom)
        .unwrap();
    assert_eq!(
        project.snapshot().received_bytes,
        bytes,
        "identical reimport must not charge twice"
    );
    drop(project);
    let mut project = Grabber::open(root.path()).unwrap();
    let result = project.run(CancellationToken::new()).await.unwrap();
    assert_eq!(result.downloaded(), 3);
    assert_eq!(
        result.pages[0].source,
        swoop_grabber::PageSource::RenderedSnapshot
    );
    assert_eq!(
        paths(&server)
            .iter()
            .filter(|path| path.as_str() == "/")
            .count(),
        1,
        "must use actual imported DOM, not original server HTML"
    );
    let index = std::fs::read_to_string(result.entry_path.unwrap()).unwrap();
    assert!(index.contains("rendered"));
    assert_eq!(
        std::fs::read(result.mirror_dir.unwrap().join(attr(&index, "img", "src"))).unwrap(),
        b"generated-image"
    );
    assert!(first_mirror.exists(), "old snapshot is retained");
}

#[tokio::test]
async fn rendered_snapshot_rejects_unknown_origin_budget_and_stale_instance() {
    let server = serve(HashMap::from([])).await;
    let root = tempfile::tempdir().unwrap();
    let mut cfg = config(&server, root.path());
    cfg.max_file_bytes = 20;
    cfg.max_total_bytes = 25;
    let mut project = Grabber::create(cfg).unwrap();
    let mut stale = Grabber::open(root.path()).unwrap();
    let url = format!("{}/", server.base);
    assert!(
        project
            .import_rendered_html("https://outside.invalid/", "<p>x")
            .is_err()
    );
    assert!(
        project
            .import_rendered_html(&format!("{}/unknown", server.base), "<p>x")
            .is_err()
    );
    assert!(project.import_rendered_html(&url, &"x".repeat(21)).is_err());
    assert!(project.import_rendered_html(&url, "").is_err());
    project
        .import_rendered_html(&url, "<p>first snapshot")
        .unwrap();
    assert!(stale.import_rendered_html(&url, "<p>stale").is_err());
    assert!(
        project
            .import_rendered_html(&url, "<p>second snapshot")
            .is_err()
    );
    assert_eq!(project.snapshot().pages[0].bytes, 17);
}

#[tokio::test]
async fn malformed_manifest_fails_without_ending_project_and_redirect_limit_is_configurable() {
    let server = serve(HashMap::from([
        ("/".into(), Reply::html("<link rel=manifest href=/bad.webmanifest><a href=/redirect>go</a><img src=/ok.png>")),
        ("/bad.webmanifest".into(), Reply::data("application/manifest+json", b"{not json")),
        ("/redirect".into(), Reply::redirect("/end".into())),
        ("/ok.png".into(), Reply::data("image/png", b"ok")),
    ]))
    .await;
    let root = tempfile::tempdir().unwrap();
    let mut cfg = config(&server, root.path());
    cfg.max_redirects = 0;
    let mut project = Grabber::create(cfg).unwrap();
    let result = project.run(CancellationToken::new()).await.unwrap();
    assert_eq!(result.failed(), 2);
    assert_eq!(result.downloaded(), 2);
    assert!(!paths(&server).iter().any(|path| path == "/end"));
    let index = std::fs::read_to_string(result.entry_path.unwrap()).unwrap();
    assert_eq!(
        attr(&index, "link", "href"),
        format!("{}/bad.webmanifest", server.base)
    );
}

fn page<'a>(
    snapshot: &'a swoop_grabber::ProjectSnapshot,
    path: &str,
) -> &'a swoop_grabber::PageRecord {
    snapshot
        .pages
        .iter()
        .find(|page| page.url.ends_with(path))
        .unwrap_or_else(|| panic!("no entry for {path}: {:?}", snapshot.pages))
}

#[tokio::test]
async fn robots_follows_rfc_9309_status_redirect_and_size_rules() {
    let rules = "User-agent: *\nDisallow: /blocked\n";
    let outside = serve(HashMap::from([(
        "/robots.txt".into(),
        Reply::data("text/plain", b"User-agent: *\nDisallow:\n"),
    )]))
    .await;
    let status = |code: u16| Reply {
        status: code,
        ..Reply::data("text/plain", b"denied")
    };
    let large = format!("{rules}{}\nDisallow: /late\n", "#".repeat(600 * 1024));
    type Case<'a> = (&'a str, Vec<(&'a str, Reply)>, bool);
    let cases: Vec<Case> = vec![
        // (case, extra routes, whether /blocked is allowed); None of the
        // denied-origin cases may fetch anything but robots.txt.
        (
            "redirect",
            vec![
                ("/robots.txt", Reply::redirect("/policy/robots.txt".into())),
                (
                    "/policy/robots.txt",
                    Reply::data("text/plain", rules.as_bytes()),
                ),
            ],
            false,
        ),
        ("unauthorized", vec![("/robots.txt", status(401))], true),
        ("forbidden", vec![("/robots.txt", status(403))], true),
        (
            "large",
            vec![("/robots.txt", Reply::data("text/plain", large.as_bytes()))],
            false,
        ),
    ];
    for (case, extra, blocked_allowed) in cases {
        let mut routes = HashMap::from([
            (
                "/".into(),
                Reply::html(r#"<a href="/ok">ok</a><a href="/blocked">no</a><a href="/late">late</a>"#),
            ),
            ("/ok".into(), Reply::html("ok")),
            ("/blocked".into(), Reply::html("blocked")),
            ("/late".into(), Reply::html("late")),
        ]);
        for (path, reply) in extra {
            routes.insert(path.into(), reply);
        }
        let server = serve(routes).await;
        let root = tempfile::tempdir().unwrap();
        let result = Grabber::create(config(&server, root.path()))
            .unwrap()
            .run(CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(page(&result, "/ok").state, PageState::Downloaded, "{case}");
        // Rules past the 500 KiB parse limit are not seen.
        assert_eq!(page(&result, "/late").state, PageState::Downloaded, "{case}");
        let blocked = &page(&result, "/blocked").state;
        if blocked_allowed {
            assert_eq!(blocked, &PageState::Downloaded, "{case}");
        } else {
            assert!(matches!(blocked, PageState::Skipped(_)), "{case}: {blocked:?}");
            assert!(!paths(&server).contains(&"/blocked".into()), "{case}");
        }
    }
    let denied: Vec<(&str, Reply, &str)> = vec![
        ("/robots.txt", status(429), "429"),
        ("/robots.txt", status(503), "503"),
        (
            "/robots.txt",
            Reply::redirect(format!("{}/robots.txt", outside.base)),
            "范围外",
        ),
    ];
    for (path, reply, reason) in denied {
        let server = serve(HashMap::from([
            ("/".into(), Reply::html("<p>home")),
            (path.into(), reply),
        ]))
        .await;
        let root = tempfile::tempdir().unwrap();
        let result = Grabber::create(config(&server, root.path()))
            .unwrap()
            .run(CancellationToken::new())
            .await
            .unwrap();
        let PageState::Skipped(error) = &result.pages[0].state else {
            panic!("{reason}: {:?}", result.pages[0].state)
        };
        assert!(error.contains(reason), "{error}");
        assert_eq!(paths(&server), ["/robots.txt"]);
    }
    assert!(paths(&outside).is_empty());
}

#[tokio::test]
async fn crawl_delay_spaces_requests_to_an_origin() {
    let mut routes = HashMap::from([
        (
            "/robots.txt".into(),
            Reply::data(
                "text/plain",
                b"User-agent: *\nCrawl-delay: 30\n\nUser-agent: SwoopGrabber\nCrawl-delay: 0.25\n",
            ),
        ),
        (
            "/".into(),
            Reply::html(r#"<img src="/1.png"><img src="/2.png"><img src="/3.png">"#),
        ),
    ]);
    for number in 1..=3 {
        routes.insert(
            format!("/{number}.png"),
            Reply::data("image/png", b"png"),
        );
    }
    let server = serve(routes).await;
    let root = tempfile::tempdir().unwrap();
    let mut cfg = config(&server, root.path());
    cfg.concurrency = 4;
    let result = Grabber::create(cfg)
        .unwrap()
        .run(CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(result.downloaded(), 4);
    let arrivals = server
        .arrivals
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, path)| path != "/robots.txt")
        .map(|(at, _)| *at)
        .collect::<Vec<_>>();
    assert_eq!(arrivals.len(), 4);
    for pair in arrivals.windows(2) {
        let gap = pair[1] - pair[0];
        assert!(gap >= Duration::from_millis(230), "requests {gap:?} apart");
    }
}

#[tokio::test]
async fn extra_domains_cover_default_ports_only() {
    let outside = serve(HashMap::from([(
        "/other-port.png".into(),
        Reply::data("image/png", b"x"),
    )]))
    .await;
    let port = outside.base.rsplit(':').next().unwrap().to_string();
    let server = serve(HashMap::from([(
        "/".into(),
        Reply::html(&format!(
            r#"<img src="http://localhost:{port}/other-port.png">"#
        )),
    )]))
    .await;
    let root = tempfile::tempdir().unwrap();
    let mut cfg = config(&server, root.path());
    cfg.allowed_domains = vec!["localhost".into()];
    let result = Grabber::create(cfg)
        .unwrap()
        .run(CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(result.pages.len(), 1, "{:?}", result.pages);
    assert_eq!(result.skipped_links, 1);
    assert!(paths(&outside).is_empty());
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

#[tokio::test]
async fn sitemaps_discover_unlinked_pages_within_scope_and_rules() {
    let outside = serve(HashMap::new()).await;
    let mut routes = HashMap::from([
        ("/".into(), Reply::html("<p>no links")),
        ("/orphan".into(), Reply::html(r#"<a href="/deeper">deeper</a>"#)),
        ("/second".into(), Reply::html("<p>second")),
        ("/deeper".into(), Reply::html("<p>too deep")),
        ("/secret".into(), Reply::html("<p>secret")),
    ]);
    routes.insert(
        "/maps/index.xml".into(),
        Reply::data(
            "application/xml",
            format!(
                "<sitemapindex><sitemap><loc>/maps/pages.xml.gz</loc></sitemap><sitemap><loc>{}/outside.xml</loc></sitemap></sitemapindex>",
                outside.base
            )
            .as_bytes(),
        ),
    );
    routes.insert(
        "/maps/pages.xml.gz".into(),
        Reply::data(
            "application/gzip",
            &gzip(b"<urlset><url><loc>/orphan</loc></url><url><loc>/second</loc></url><url><loc>/secret</loc></url></urlset>"),
        ),
    );
    let server = serve_with(|base| {
        // robots.txt Sitemap lines are absolute; an out-of-scope one is ignored.
        routes.insert(
            "/robots.txt".into(),
            Reply::data(
                "text/plain",
                format!("User-agent: *\nDisallow: /secret\nSitemap: {base}/maps/index.xml\nSitemap: https://elsewhere.invalid/map.xml\n").as_bytes(),
            ),
        );
        routes
    })
    .await;
    let root = tempfile::tempdir().unwrap();
    let mut cfg = config(&server, root.path());
    cfg.max_depth = 1;
    cfg.capture.sitemaps = true;
    let result = Grabber::create(cfg)
        .unwrap()
        .run(CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(result.status, ProjectStatus::Complete);
    assert_eq!(result.failed(), 0, "{:?}", result.pages);
    for path in ["/orphan", "/second", "/maps/index.xml", "/maps/pages.xml.gz"] {
        assert_eq!(page(&result, path).state, PageState::Downloaded, "{path}");
    }
    assert!(page(&result, "/maps/pages.xml.gz").sitemap);
    assert_eq!(page(&result, "/orphan").depth, 1);
    assert!(matches!(page(&result, "/secret").state, PageState::Skipped(_)));
    assert!(!result.pages.iter().any(|page| page.url.ends_with("/deeper")));
    assert!(paths(&outside).is_empty());
    assert!(!paths(&server).contains(&"/secret".into()));
    // Sitemaps are crawl input, not part of the offline copy.
    let mirror = std::fs::read_dir(result.mirror_dir.unwrap()).unwrap().count();
    assert_eq!(mirror, 3);

    // Without declared sitemaps the guessed /sitemap.xml is tried; its absence is no failure.
    let server = serve(HashMap::from([("/".into(), Reply::html("<p>home"))])).await;
    let root = tempfile::tempdir().unwrap();
    let mut cfg = config(&server, root.path());
    cfg.capture.sitemaps = true;
    let result = Grabber::create(cfg)
        .unwrap()
        .run(CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(result.status, ProjectStatus::Complete);
    assert_eq!(result.failed(), 0);
    assert!(matches!(page(&result, "/sitemap.xml").state, PageState::Skipped(_)));

    // Off by default: no sitemap request at all.
    let server = serve(HashMap::from([("/".into(), Reply::html("<p>home"))])).await;
    let root = tempfile::tempdir().unwrap();
    Grabber::create(config(&server, root.path()))
        .unwrap()
        .run(CancellationToken::new())
        .await
        .unwrap();
    assert!(!paths(&server).iter().any(|path| path.contains("sitemap")));
}

#[tokio::test]
async fn guessed_sitemaps_answered_with_a_page_are_skipped() {
    let shell = Reply::html("<!DOCTYPE html><div id=app></div>");
    for (case, sitemap) in [("app shell", shell), ("redirect home", Reply::redirect("/".into()))] {
        let server = serve(HashMap::from([
            ("/".into(), Reply::html("<!DOCTYPE html><p>home")),
            ("/sitemap.xml".into(), sitemap),
        ]))
        .await;
        let root = tempfile::tempdir().unwrap();
        let mut cfg = config(&server, root.path());
        cfg.capture.sitemaps = true;
        let mut project = Grabber::create(cfg.clone()).unwrap();
        let result = project.run(CancellationToken::new()).await.unwrap();
        assert_eq!(result.failed(), 0, "{case}: {:?}", result.pages);
        assert!(matches!(page(&result, "/sitemap.xml").state, PageState::Skipped(_)), "{case}");

        // Such a page is not handed to the browser either: rendering every
        // page with a browser that cannot start fails the home page only.
        let browser = tempfile::NamedTempFile::new().unwrap();
        cfg.render.enabled = true;
        cfg.render.every_html_page = true;
        cfg.render.executable = browser.path().to_path_buf();
        project.update_config(cfg).unwrap();
        let result = project.run(CancellationToken::new()).await.unwrap();
        assert!(matches!(result.pages[0].state, PageState::Failed(_)), "{case}: {:?}", result.pages[0]);
        assert!(matches!(page(&result, "/sitemap.xml").state, PageState::Skipped(_)), "{case}");
    }
}

#[tokio::test]
async fn sitemap_pages_leave_room_for_the_start_page_resources() {
    let listed = (0..300).map(|number| format!("<url><loc>/listed/{number}</loc></url>")).collect::<String>();
    let home = format!(
        r#"<link rel="stylesheet" href="/site.css"><img src="/logo.png"><!-- {} -->"#,
        "slow ".repeat(400)
    );
    let server = serve(HashMap::from([
        ("/".into(), Reply { slow: true, ..Reply::html(&home) }),
        ("/site.css".into(), Reply::data("text/css", b"body { color: red }")),
        ("/logo.png".into(), Reply::data("image/png", b"logo")),
        (
            "/sitemap.xml".into(),
            Reply::data("application/xml", format!("<urlset>{listed}</urlset>").as_bytes()),
        ),
    ]))
    .await;
    let root = tempfile::tempdir().unwrap();
    let mut cfg = config(&server, root.path());
    cfg.capture.sitemaps = true;
    cfg.max_pages = 50;
    let result = Grabber::create(cfg).unwrap().run(CancellationToken::new()).await.unwrap();
    assert_eq!(result.status, ProjectStatus::Limited);
    assert_eq!(result.pages.len(), 50);
    for path in ["/site.css", "/logo.png"] {
        assert_eq!(page(&result, path).state, PageState::Downloaded, "{path}");
    }
}

#[tokio::test]
async fn saved_files_named_sitemaps_are_read_in_the_same_run() {
    let index = b"<sitemapindex><sitemap><loc>/maps/child.xml</loc></sitemap></sitemapindex>";
    let routes = |home: &str| {
        HashMap::from([
            ("/".into(), Reply::html(home)),
            ("/sitemap.xml".into(), Reply::data("application/xml", index)),
            (
                "/maps/child.xml".into(),
                Reply::data("application/xml", b"<urlset><url><loc>/orphan</loc></url></urlset>"),
            ),
            ("/orphan".into(), Reply::html("<p>orphan")),
        ])
    };
    // Turned on for a project that already saved both files through ordinary links.
    let server = serve(routes(r#"<a href="/sitemap.xml">map</a><a href="/maps/child.xml">child</a>"#)).await;
    let root = tempfile::tempdir().unwrap();
    let mut cfg = config(&server, root.path());
    let mut project = Grabber::create(cfg.clone()).unwrap();
    let result = project.run(CancellationToken::new()).await.unwrap();
    assert_eq!(page(&result, "/maps/child.xml").state, PageState::Downloaded);
    assert!(!result.pages.iter().any(|page| page.url.ends_with("/orphan")));
    cfg.capture.sitemaps = true;
    project.update_config(cfg).unwrap();
    let result = project.run(CancellationToken::new()).await.unwrap();
    assert_eq!(result.status, ProjectStatus::Complete);
    assert_eq!(page(&result, "/orphan").state, PageState::Downloaded);
    assert!(page(&result, "/sitemap.xml").sitemap && page(&result, "/maps/child.xml").sitemap);

    // A file saved earlier in the same run and then listed by a sitemap index.
    let server = serve(routes(r#"<img src="/maps/child.xml">"#)).await;
    let root = tempfile::tempdir().unwrap();
    let mut cfg = config(&server, root.path());
    cfg.capture.sitemaps = true;
    let result = Grabber::create(cfg).unwrap().run(CancellationToken::new()).await.unwrap();
    assert_eq!(result.status, ProjectStatus::Complete);
    assert_eq!(page(&result, "/orphan").state, PageState::Downloaded);
    let child = paths(&server).iter().filter(|path| path.as_str() == "/maps/child.xml").count();
    assert_eq!(child, 1, "the saved file is read, not fetched again");
}

#[tokio::test]
async fn rendered_snapshots_cannot_replace_sitemaps() {
    let server = serve(HashMap::from([
        ("/".into(), Reply::html("<p>home")),
        (
            "/sitemap.xml".into(),
            Reply::data("application/xml", b"<urlset><url><loc>/listed</loc></url></urlset>"),
        ),
        ("/listed".into(), Reply::html("<p>listed")),
    ]))
    .await;
    let root = tempfile::tempdir().unwrap();
    let mut cfg = config(&server, root.path());
    cfg.capture.sitemaps = true;
    let mut project = Grabber::create(cfg).unwrap();
    project.run(CancellationToken::new()).await.unwrap();
    let sitemap = format!("{}/sitemap.xml", server.base);
    let error = project
        .import_rendered_html(&sitemap, "<html><head><meta charset=utf-8></head><body>map</body></html>")
        .unwrap_err()
        .to_string();
    assert!(error.contains("站点地图"), "{error}");
    let result = project.run(CancellationToken::new()).await.unwrap();
    assert_eq!(result.status, ProjectStatus::Complete);
    assert_eq!(result.failed(), 0, "{:?}", result.pages);
    assert_eq!(page(&result, "/listed").state, PageState::Downloaded);
}

#[tokio::test]
async fn saved_entries_that_no_longer_read_fail_without_ending_the_run() {
    // A gzip sitemap that inflates past a file limit lowered after it was saved.
    let padded = format!("<urlset><url><loc>/listed</loc></url>{}</urlset>", " ".repeat(4000));
    let server = serve(HashMap::from([
        ("/".into(), Reply::html("<p>home")),
        ("/sitemap.xml".into(), Reply::data("application/gzip", &gzip(padded.as_bytes()))),
        ("/listed".into(), Reply::html("<p>listed")),
    ]))
    .await;
    let root = tempfile::tempdir().unwrap();
    let mut cfg = config(&server, root.path());
    cfg.capture.sitemaps = true;
    let mut project = Grabber::create(cfg.clone()).unwrap();
    let result = project.run(CancellationToken::new()).await.unwrap();
    assert_eq!(page(&result, "/sitemap.xml").state, PageState::Downloaded);
    cfg.max_file_bytes = 1000;
    project.update_config(cfg).unwrap();
    for _ in 0..2 {
        let result = project.run(CancellationToken::new()).await.unwrap();
        assert_eq!(result.status, ProjectStatus::Complete);
        let PageState::Failed(error) = &page(&result, "/sitemap.xml").state else {
            panic!("{:?}", result.pages)
        };
        assert!(error.contains("单文件字节上限"), "{error}");
        assert_eq!(page(&result, "/listed").state, PageState::Downloaded);
    }

    // A saved HTML page that robots.txt later declares a sitemap.
    let server = serve_with(|base| {
        HashMap::from([
            ("/".into(), Reply::html(r#"<a href="/page">page</a>"#)),
            ("/page".into(), Reply::html("<!DOCTYPE html><p>page")),
            (
                "/robots.txt".into(),
                Reply::data("text/plain", format!("User-agent: *\nSitemap: {base}/page\n").as_bytes()),
            ),
        ])
    })
    .await;
    let root = tempfile::tempdir().unwrap();
    let mut cfg = config(&server, root.path());
    let mut project = Grabber::create(cfg.clone()).unwrap();
    let result = project.run(CancellationToken::new()).await.unwrap();
    assert_eq!(page(&result, "/page").state, PageState::Downloaded);
    cfg.capture.sitemaps = true;
    project.update_config(cfg).unwrap();
    for _ in 0..2 {
        let result = project.run(CancellationToken::new()).await.unwrap();
        assert_eq!(result.status, ProjectStatus::Complete);
        assert_eq!(result.pages[0].state, PageState::Downloaded);
    }
}

fn state_files(root: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(root.join(".swoop-grabber"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("state-"))
        .collect()
}

#[tokio::test]
async fn state_snapshots_are_pruned_and_paths_stay_plain() {
    let index = (0..40)
        .map(|number| format!(r#"<img src="/{number}.png">"#))
        .collect::<String>();
    let mut routes = HashMap::from([("/".into(), Reply::html(&index))]);
    for number in 0..40 {
        routes.insert(
            format!("/{number}.png"),
            Reply::data("image/png", format!("png {number}").as_bytes()),
        );
    }
    let server = serve(routes).await;
    let root = tempfile::tempdir().unwrap();
    let mut project = Grabber::create(config(&server, root.path())).unwrap();
    let mut result = project.run(CancellationToken::new()).await.unwrap();
    // Every run saves when it starts and when it ends, so more snapshots are
    // written than kept however quickly the runs finish.
    for _ in 0..2 {
        result = project.run(CancellationToken::new()).await.unwrap();
    }
    assert_eq!(result.downloaded(), 41);
    assert!(result.revision >= 7, "revision {}", result.revision);
    let files = state_files(root.path());
    assert_eq!(files.len(), 3, "old snapshots must be pruned: {files:?}");
    assert!(files.contains(&format!("state-{:020}.json", result.revision)), "{files:?}");
    // The newest snapshot holds the final result.
    let reopened = Grabber::open(root.path()).unwrap().snapshot();
    assert_eq!(reopened.revision, result.revision);
    assert_eq!(reopened.downloaded(), 41);
    for path in [
        Some(&reopened.config.output_dir),
        reopened.mirror_dir.as_ref(),
        reopened.entry_path.as_ref(),
    ] {
        let path = path.unwrap().display().to_string();
        assert!(!path.starts_with(r"\\?\"), "verbatim path leaked: {path}");
    }
}

#[tokio::test]
async fn project_with_missing_browser_opens_and_reports_specific_config_errors() {
    let server = serve(HashMap::from([("/".into(), Reply::html("<p>home"))])).await;
    let root = tempfile::tempdir().unwrap();
    let browser = tempfile::NamedTempFile::new().unwrap();
    let mut cfg = config(&server, root.path());
    cfg.render.enabled = true;
    cfg.render.executable = browser.path().to_path_buf();
    Grabber::create(cfg).unwrap();
    drop(browser);
    // Moved or uninstalled browser: the project still opens so it can be fixed.
    let mut project = Grabber::open(root.path()).unwrap();
    let error = project
        .run(CancellationToken::new())
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("找不到动态渲染浏览器"), "{error}");
    let saved = project.snapshot().config;
    let mut moved = saved.clone();
    moved.start_url = format!("{}/other", server.base);
    moved.render.enabled = false;
    let error = project.update_config(moved).unwrap_err().to_string();
    assert!(error.contains("起始网址"), "{error}");
    let mut moved = saved.clone();
    moved.output_dir = root.path().join("elsewhere");
    moved.render.enabled = false;
    let error = project.update_config(moved).unwrap_err().to_string();
    assert!(error.contains("目录"), "{error}");
    let mut fixed = saved;
    fixed.render.enabled = false;
    project.update_config(fixed).unwrap();
    let result = project.run(CancellationToken::new()).await.unwrap();
    assert_eq!(result.downloaded(), 1);
}

/// Browser processes and temporary profiles a project's renders left behind.
async fn render_leftovers(project: &Grabber) -> (usize, usize) {
    use sha2::Digest;
    let output = project.snapshot().config.output_dir;
    let digest = format!(
        "{:x}",
        sha2::Sha256::digest(output.as_os_str().as_encoded_bytes())
    );
    let marker = format!("swoop-render-{}", &digest[..16]);
    let profiles = std::fs::read_dir(std::env::temp_dir().join(&marker))
        .map(|entries| entries.count())
        .unwrap_or(0);
    let mut processes = usize::MAX;
    for _ in 0..20 {
        #[cfg(windows)]
        let output = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!(
                    "@(Get-CimInstance Win32_Process | Where-Object {{ $_.ProcessId -ne $PID -and $_.CommandLine -like '*{marker}*' }}).Count"
                ),
            ])
            .output()
            .unwrap();
        #[cfg(not(windows))]
        let output = std::process::Command::new("pgrep")
            .args(["-f", &marker])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        processes = if cfg!(windows) {
            text.trim().parse().unwrap()
        } else {
            text.lines().count()
        };
        if processes == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    (processes, profiles)
}

fn renderer_binary() -> std::path::PathBuf {
    std::env::var_os("SWOOP_GRABBER_CHROMIUM")
        .expect(
            "set SWOOP_GRABBER_CHROMIUM to an explicitly chosen Chrome/Chromium/Edge executable",
        )
        .into()
}

#[tokio::test]
#[ignore = "requires an explicitly configured local Chromium executable"]
async fn real_chromium_renders_javascript_and_blocks_outside_origin() {
    let outside = serve(HashMap::from([(
        "/outside.png".into(),
        Reply::data("image/png", b"outside"),
    )]))
    .await;
    let source = format!(
        r#"<!doctype html><html><head><title>fixture</title></head><body><div id="app"></div><script>
        setTimeout(() => {{ const img = document.createElement('img'); img.src='/generated.png'; document.querySelector('#app').append(img);
        const outside = new Image(); outside.src='{}/outside.png'; }}, 20);
        </script></body></html>"#,
        outside.base
    );
    let server = serve(HashMap::from([
        ("/".into(), Reply::html(&source)),
        (
            "/generated.png".into(),
            Reply::data("image/png", b"rendered-node"),
        ),
    ]))
    .await;
    let root = tempfile::tempdir().unwrap();
    let mut cfg = config(&server, root.path());
    cfg.render.enabled = true;
    cfg.render.executable = renderer_binary();
    cfg.render.virtual_time_ms = 500;
    cfg.render.timeout_secs = 20;
    let mut project = Grabber::create(cfg).unwrap();
    let result = project.run(CancellationToken::new()).await.unwrap();
    assert_eq!(result.failed(), 0, "{:?}", result.pages);
    assert_eq!(result.downloaded(), 2);
    assert_eq!(
        result.pages[0].source,
        swoop_grabber::PageSource::BrowserRendered
    );
    assert!(result.rendered_network_bytes > 0);
    // Only the stored DOM and the image count; the static page body is not read.
    assert_eq!(
        result.received_bytes,
        result.pages.iter().map(|page| page.bytes).sum::<u64>()
    );
    assert_eq!(render_leftovers(&project).await, (0, 0));
    assert!(
        paths(&outside).is_empty(),
        "renderer must not reach another origin: {:?}",
        paths(&outside)
    );
    let index = std::fs::read_to_string(result.entry_path.unwrap()).unwrap();
    assert_eq!(
        std::fs::read(
            result
                .mirror_dir
                .unwrap()
                .join(attr(&index, "#app img", "src"))
        )
        .unwrap(),
        b"rendered-node"
    );
    let before = paths(&server).len();
    let mut recovered = Grabber::open(root.path()).unwrap();
    let again = recovered.run(CancellationToken::new()).await.unwrap();
    assert_eq!(again.rendered_network_bytes, result.rendered_network_bytes);
    assert_eq!(paths(&server).len(), before);
}

#[tokio::test]
#[ignore = "requires an explicitly configured local Chromium executable"]
async fn real_chromium_timeout_dom_and_network_limits_fail_explicitly() {
    for case in ["timeout", "dom", "network"] {
        let server = serve(HashMap::from([(
            "/".into(),
            Reply::html(match case {
                "timeout" => "<html><script>while(true){}</script></html>",
                _ => "<html><body><script>document.body.textContent='x'.repeat(50000)</script></body></html>",
            }),
        )]))
        .await;
        let root = tempfile::tempdir().unwrap();
        let mut cfg = config(&server, root.path());
        cfg.render.enabled = true;
        cfg.render.executable = renderer_binary();
        cfg.render.virtual_time_ms = 500;
        cfg.render.timeout_secs = if case == "timeout" { 1 } else { 15 };
        if case == "dom" {
            cfg.render.max_dom_bytes = 100;
        }
        if case == "network" {
            cfg.render.max_network_bytes = 1;
        }
        let mut project = Grabber::create(cfg).unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(20),
            project.run(CancellationToken::new()),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result.failed(), 1, "{case}: {:?}", result.pages);
        let PageState::Failed(error) = &result.pages[0].state else {
            unreachable!()
        };
        assert!(
            error.contains(match case {
                "timeout" => "超时",
                "dom" => "DOM",
                _ => "流量",
            }),
            "{case}: {error}"
        );
        assert!(result.entry_path.is_none());
        assert_eq!(render_leftovers(&project).await, (0, 0), "{case}");
    }
}

#[tokio::test]
#[ignore = "requires an explicitly configured local Chromium executable"]
async fn real_chromium_cancellation_stops_browser_and_releases_project() {
    let server = serve(HashMap::from([(
        "/".into(),
        Reply::html("<html><script>while(true){}</script></html>"),
    )]))
    .await;
    let root = tempfile::tempdir().unwrap();
    let mut cfg = config(&server, root.path());
    cfg.render.enabled = true;
    cfg.render.executable = renderer_binary();
    cfg.render.timeout_secs = 30;
    let mut project = Grabber::create(cfg).unwrap();
    let stop = CancellationToken::new();
    let run_stop = stop.clone();
    let mut run = tokio::spawn(async move { project.run(run_stop).await.unwrap() });
    for _ in 0..100 {
        if paths(&server)
            .iter()
            .filter(|path| path.as_str() == "/")
            .count()
            >= 2
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        paths(&server)
            .iter()
            .filter(|path| path.as_str() == "/")
            .count()
            >= 2,
        "browser never loaded fixture"
    );
    let start = std::time::Instant::now();
    stop.cancel();
    let snapshot = tokio::time::timeout(Duration::from_secs(3), &mut run)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.status, ProjectStatus::Cancelled);
    assert!(start.elapsed() < Duration::from_secs(3));
    let mut reopened = Grabber::open(root.path()).unwrap();
    assert_eq!(render_leftovers(&reopened).await, (0, 0));
    let mut config = reopened.snapshot().config;
    config.render.enabled = false;
    reopened.update_config(config).unwrap();
    assert_eq!(
        reopened
            .run(CancellationToken::new())
            .await
            .unwrap()
            .downloaded(),
        1
    );
}
