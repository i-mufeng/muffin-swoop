//! 可编排响应的本地 HTTP 服务：验证引擎面对不守规矩的服务器时，要么得到完整一致的文件，要么不标记完成。
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use swoop_core::{AddOptions, Config, Engine, FtpTaskOptions, Store, TaskId, TaskRecord, TaskStatus};

/// 请求里的 `Range: bytes=a-b`；`b` 省略时为 None。
type Range = Option<(u64, Option<u64>)>;

struct Reply {
    status: &'static str,
    headers: Vec<String>,
    body: Vec<u8>,
    /// 按 chunked 发送；`abort` 为真时发完正文不写结束块就断开，客户端得到的是传输错误而不是正常结束。
    chunked: bool,
    abort: bool,
    /// 每 16 KiB 停顿，给暂停和观察进度留出时间
    pace: Duration,
}
impl Reply {
    fn new(status: &'static str, body: Vec<u8>) -> Self {
        Self { status, headers: Vec::new(), body, chunked: false, abort: false, pace: Duration::ZERO }
    }
    fn header(mut self, line: impl Into<String>) -> Self {
        self.headers.push(line.into());
        self
    }
}

/// 规矩的应答：有 Range 给 206 和对应片段，否则 200 全文。
fn honest(body: &[u8], range: Range) -> Reply {
    match range {
        Some((start, end)) => {
            let last = end.unwrap_or(body.len() as u64 - 1).min(body.len() as u64 - 1);
            Reply::new("206 Partial Content", body[start as usize..=last as usize].to_vec())
                .header(format!("Content-Range: bytes {start}-{last}/{}", body.len()))
        }
        None => Reply::new("200 OK", body.to_vec()),
    }
}

struct Server {
    url: String,
    /// 依次收到的请求的 Range
    requests: Arc<Mutex<Vec<Range>>>,
}

fn serve(handler: impl Fn(Range, usize) -> Reply + Send + Sync + 'static) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/file.bin", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let (handler, seen) = (Arc::new(handler), requests.clone());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { break };
            let (handler, seen) = (handler.clone(), seen.clone());
            std::thread::spawn(move || {
                let _ = respond(stream, handler.as_ref(), &seen);
            });
        }
    });
    Server { url, requests }
}

fn respond(
    mut stream: TcpStream,
    handler: &(dyn Fn(Range, usize) -> Reply + Send + Sync),
    seen: &Mutex<Vec<Range>>,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut range = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            // 回退到单连接时，其他 worker 可能刚建立连接就被取消，尚未发完请求头。
            return Ok(());
        }
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
            let (start, end) = value.trim().split_once('-').unwrap();
            range = Some((start.parse().unwrap(), end.parse().ok()));
        }
    }
    let number = {
        let mut seen = seen.lock().unwrap();
        seen.push(range);
        seen.len() - 1
    };
    let reply = handler(range, number);
    let mut head = format!("HTTP/1.1 {}\r\nConnection: close\r\n", reply.status);
    for line in &reply.headers {
        head += &format!("{line}\r\n");
    }
    head += &if reply.chunked {
        "Transfer-Encoding: chunked\r\n\r\n".to_owned()
    } else {
        format!("Content-Length: {}\r\n\r\n", reply.body.len())
    };
    stream.write_all(head.as_bytes())?;
    for piece in reply.body.chunks(16 * 1024) {
        if reply.chunked {
            write!(stream, "{:x}\r\n", piece.len())?;
            stream.write_all(piece)?;
            stream.write_all(b"\r\n")?;
        } else {
            stream.write_all(piece)?;
        }
        std::thread::sleep(reply.pace);
    }
    if reply.chunked && !reply.abort {
        stream.write_all(b"0\r\n\r\n")?;
    }
    stream.flush()
}

#[test]
fn cancelled_connections_are_not_counted_as_full_download_requests() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let seen = Mutex::new(Vec::new());
    for partial in ["", "GET /file.bin HTTP/1.1\r\n"] {
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client.write_all(partial.as_bytes()).unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let (stream, _) = listener.accept().unwrap();
        respond(stream, &|_, _| Reply::new("200 OK", vec![]), &seen).unwrap();
    }
    assert!(seen.lock().unwrap().is_empty());
}

fn body(len: usize, seed: u32) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect()
}

fn configure(engine: Engine) -> Engine {
    let mut policy = engine.network_policy();
    policy.use_system_proxy = false;
    policy.retry_delay_ms = 20;
    policy.retry_max_delay_ms = 50;
    engine.set_network_policy(policy).unwrap();
    engine
}

fn engine(rt: &tokio::runtime::Runtime, connections: usize) -> Engine {
    configure(Engine::new(rt.handle().clone(), Config { connections, min_segment: 64 * 1024, ..Config::default() }))
}

fn stored_engine(rt: &tokio::runtime::Runtime, connections: usize, store: &Arc<Store>) -> Engine {
    configure(Engine::with_store(
        rt.handle().clone(),
        Config { connections, min_segment: 64 * 1024, ..Config::default() },
        store.clone(),
    ))
}

fn add(engine: &Engine, server: &Server, dir: &Path) -> TaskId {
    engine.add(AddOptions { url: server.url.clone(), dir: dir.into(), ..Default::default() }).unwrap()
}

fn wait_until(label: &str, condition: impl Fn() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < Duration::from_secs(15), "等待 {label} 超时");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// 等任务离开活动状态且运行已经完全退出（文件句柄和目标占用都已释放）。
fn settled(engine: &Engine, id: TaskId) -> TaskStatus {
    wait_until("任务结束", || {
        !engine.snapshot_one(id).unwrap().status.is_active() && engine.queues().iter().all(|q| q.active_count == 0)
    });
    engine.snapshot_one(id).unwrap().status
}

#[test]
fn accept_ranges_on_a_200_probe_reply_downloads_once_over_one_connection() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let data = Arc::new(body(512 * 1024 + 7, 1));
    let served = data.clone();
    let server = serve(move |_, _| Reply::new("200 OK", served.to_vec()).header("Accept-Ranges: bytes"));
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(&rt, 4);
    let id = add(&engine, &server, dir.path());
    assert_eq!(settled(&engine, id), TaskStatus::Completed);
    let task = engine.snapshot_one(id).unwrap();
    assert!(!task.resumable);
    assert_eq!(task.segments.len(), 1);
    assert!(std::fs::read(task.path).unwrap() == *data);
    assert_eq!(server.requests.lock().unwrap().len(), 2, "探测 1 次 + 整体下载 1 次");
}

#[test]
fn servers_rejecting_ranges_at_probe_or_transfer_still_download_the_whole_file() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let data = Arc::new(body(256 * 1024 + 7, 91));
    for status in ["400 Bad Request", "403 Forbidden", "416 Range Not Satisfiable"] {
        for accepts_probe in [false, true] {
            let served = data.clone();
            let server = serve(move |range, _| match range {
                Some((0, Some(0))) if accepts_probe => honest(&served, range),
                Some(_) => Reply::new(status, vec![]),
                None => honest(&served, None),
            });
            let dir = tempfile::tempdir().unwrap();
            let engine = engine(&rt, 4);
            let id = add(&engine, &server, dir.path());
            assert_eq!(settled(&engine, id), TaskStatus::Completed, "{status}, probe={accepts_probe}");
            let task = engine.snapshot_one(id).unwrap();
            assert!(!task.resumable);
            assert_eq!(task.segments.len(), 1);
            assert!(std::fs::read(task.path).unwrap() == *data);
            let requests = server.requests.lock().unwrap();
            assert_eq!(requests.iter().filter(|r| r.is_none()).count(), if accepts_probe { 1 } else { 2 });
        }
    }
}

#[test]
fn an_expired_link_keeps_the_last_valid_piece_when_the_full_request_also_fails() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = serve(|range, _| match range {
        Some((0, Some(0))) => honest(b"abcdef", range),
        Some((0, _)) => honest(b"abcdef", Some((0, Some(2)))),
        _ => Reply::new("403 Forbidden", vec![]),
    });
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::in_memory().unwrap());
    let engine = stored_engine(&rt, 1, &store);
    let id = add(&engine, &server, dir.path());
    assert!(settled(&engine, id).is_expired_link());
    assert_eq!(engine.snapshot_one(id).unwrap().downloaded, 3);
    assert_eq!(store.load_tasks().unwrap()[0].segments.total_downloaded(), 3);
    assert_eq!(
        server.requests.lock().unwrap().as_slice(),
        &[Some((0, Some(0))), Some((0, Some(5))), Some((3, Some(5))), None]
    );
}

#[test]
fn capped_ranges_make_progress_without_spending_retries() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let data = Arc::new(body(384 * 1024 + 7, 92));
    let served = data.clone();
    let server = serve(move |range, _| {
        let (start, end) = range.expect("保持分段下载");
        let last = (start + 8191).min(end.unwrap());
        let mut reply = honest(&served, Some((start, Some(last))));
        reply.chunked = start % 16384 == 0;
        reply
    });
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(&rt, 3);
    let mut policy = engine.network_policy();
    policy.retries = 0;
    engine.set_network_policy(policy).unwrap();
    let id = add(&engine, &server, dir.path());
    assert_eq!(settled(&engine, id), TaskStatus::Completed);
    let task = engine.snapshot_one(id).unwrap();
    assert!(task.resumable);
    assert!(std::fs::read(task.path).unwrap() == *data);
    assert!(server.requests.lock().unwrap().len() > 40);
}

#[test]
fn an_unusable_partial_probe_never_publishes_only_the_first_piece() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    for value in ["bytes 0-0/*", "bytes 0-0/0", "bytes 1-1/6", "bytes 0-1/6", "items 0-0/6", "0"] {
        let server = serve(move |range, _| match range {
            Some(_) => {
                let piece = if value == "bytes 0-1/6" { b"ab".to_vec() } else { vec![1] };
                Reply::new("206 Partial Content", piece).header(format!("Content-Range: {value}"))
            }
            None => Reply::new("200 OK", b"abcdef".to_vec()),
        });
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(&rt, 2);
        let id = add(&engine, &server, dir.path());
        assert_eq!(settled(&engine, id), TaskStatus::Completed, "{value}");
        let task = engine.snapshot_one(id).unwrap();
        assert!(!task.resumable);
        assert_eq!(std::fs::read(task.path).unwrap(), b"abcdef");
    }
}

#[test]
fn an_unrequested_partial_response_or_login_page_does_not_replace_the_file() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    for html in [true, false] {
        let server = serve(move |range, _| match range {
            Some((0, Some(0))) => honest(b"abcdef", range),
            Some(_) => Reply::new("403 Forbidden", vec![]),
            None if html => Reply::new("200 OK", b"signIn".to_vec()).header("Content-Type: text/html; charset=utf-8"),
            None => honest(b"abcdef", Some((0, Some(2)))),
        });
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(&rt, 1);
        let id = add(&engine, &server, dir.path());
        let status = settled(&engine, id);
        let reason = if html { "网页" } else { "数据范围" };
        assert!(matches!(&status, TaskStatus::Failed(e) if e.contains(reason)), "{status:?}");
        assert!(!engine.snapshot_one(id).unwrap().path.exists());
    }
}

#[test]
fn chunked_fallback_must_end_at_the_probed_size_even_on_a_chunk_boundary() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    for size in [6, 16 * 1024] {
        let server = serve(move |range, _| match range {
            Some((0, Some(0))) => {
                Reply::new("206 Partial Content", vec![1]).header(format!("Content-Range: bytes 0-0/{size}"))
            }
            Some(_) => Reply::new("416 Range Not Satisfiable", vec![]),
            None => {
                let mut reply = Reply::new("200 OK", vec![1; size + 2]);
                reply.chunked = true;
                reply
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(&rt, 1);
        let id = add(&engine, &server, dir.path());
        let status = settled(&engine, id);
        assert!(matches!(&status, TaskStatus::Failed(e) if e.contains("远端文件发生了变化")), "{status:?}");
        let task = engine.snapshot_one(id).unwrap();
        assert!(!task.path.exists());
        assert!(task.downloaded < size as u64);
    }
}

#[test]
fn a_partial_response_cannot_write_beyond_its_declared_range() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    for chunked in [false, true] {
        let server = serve(move |range, _| match range {
            Some((0, Some(0))) => honest(b"abcdef", range),
            _ => {
                let mut reply =
                    Reply::new("206 Partial Content", b"abxxxx".to_vec()).header("Content-Range: bytes 0-1/6");
                reply.chunked = chunked;
                reply
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(&rt, 1);
        let id = add(&engine, &server, dir.path());
        let status = settled(&engine, id);
        assert!(matches!(&status, TaskStatus::Failed(e) if e.contains("数据范围")), "{status:?}");
        assert!(!engine.snapshot_one(id).unwrap().path.exists());
    }
}

#[test]
fn ranges_honoured_only_by_the_probe_fall_back_to_one_full_download() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let data = Arc::new(body(512 * 1024 + 7, 2));
    let served = data.clone();
    let server = serve(move |range, _| match range {
        Some((0, Some(0))) => honest(&served, range),
        _ => Reply::new("200 OK", served.to_vec()),
    });
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(&rt, 4);
    let id = add(&engine, &server, dir.path());
    assert_eq!(settled(&engine, id), TaskStatus::Completed);
    let task = engine.snapshot_one(id).unwrap();
    assert!(std::fs::read(task.path).unwrap() == *data);
    assert_eq!(task.downloaded, data.len() as u64);
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.iter().filter(|range| range.is_none()).count(), 1, "回退只发一个不带 Range 的请求");
}

/// 探测和前半段来自旧版本，后半段来自新版本（下载中途文件被替换，或 CDN 各节点版本不一）。
#[test]
fn segments_from_another_version_never_complete_and_the_retry_is_one_consistent_version() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let len = 512 * 1024;
    let (old, new) = (Arc::new(body(len, 3)), Arc::new(body(len, 4)));
    for validator in ["ETag", "Last-Modified"] {
        let (v1, v2) = (old.clone(), new.clone());
        let value = move |new: bool| match (validator, new) {
            ("ETag", false) => "\"v1\"",
            ("ETag", true) => "\"v2\"",
            (_, false) => "Sun, 11 Oct 2026 12:00:00 GMT",
            (_, true) => "Sun, 11 Oct 2026 12:00:01 GMT",
        };
        let server = serve(move |range, _| {
            let from_new = range.is_some_and(|(start, _)| start >= len as u64 / 2);
            honest(if from_new { &v2 } else { &v1 }, range).header(format!("{validator}: {}", value(from_new)))
        });
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(&rt, 4);
        let id = add(&engine, &server, dir.path());
        let status = settled(&engine, id);
        let target = engine.snapshot_one(id).unwrap().path;
        if validator == "ETag" {
            assert!(matches!(&status, TaskStatus::Failed(error) if error.contains("远端文件发生了变化")), "{status:?}");
            assert!(!target.exists(), "拼接出的文件不能发布");
            // 服务器仍然新旧混杂：重试只用一个连接取整份文件，得到的必然是同一个版本。
            engine.resume(id).unwrap();
            assert_eq!(settled(&engine, id), TaskStatus::Completed);
        } else {
            // 修改时间不同不足以判定换了版本：同一次运行里直接改用单连接取整份文件。
            assert_eq!(status, TaskStatus::Completed);
        }
        assert!(std::fs::read(&target).unwrap() == *old, "{validator}");
        assert_eq!(engine.snapshot_one(id).unwrap().segments.len(), 1);
    }
}

/// 下载脚本把 Last-Modified 写成应答时刻，每个响应都不一样：照常多连接下载，不当成远端换了版本。
#[test]
fn a_last_modified_stamped_with_the_response_time_keeps_the_multi_connection_download() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let data = Arc::new(body(512 * 1024, 17));
    let served = data.clone();
    let server = serve(move |range, number| {
        let now = format!("Sun, 11 Oct 2026 12:00:{:02} GMT", number % 60);
        honest(&served, range).header(format!("Date: {now}")).header(format!("Last-Modified: {now}"))
    });
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(&rt, 4);
    let id = add(&engine, &server, dir.path());
    assert_eq!(settled(&engine, id), TaskStatus::Completed);
    let task = engine.snapshot_one(id).unwrap();
    assert!(task.segments.len() >= 4);
    assert!(std::fs::read(task.path).unwrap() == *data);
    let from_start = server.requests.lock().unwrap().iter().filter(|range| matches!(range, Some((0, _)))).count();
    assert_eq!(from_start, 2, "探测 1 次 + 第 0 段 1 次，没有从头重下");
}

/// 各镜像节点内容相同、修改时间不同：改用单连接后中途断线，续传的响应又来自另一个节点，
/// 仍在同一次运行里接着下完。
#[test]
fn mirrors_with_different_modification_times_finish_in_one_run_even_after_a_dropped_connection() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let len = 512 * 1024;
    let data = Arc::new(body(len, 18));
    let served = data.clone();
    let dropped = Arc::new(AtomicBool::new(false));
    let once = dropped.clone();
    let server = serve(move |range, _| {
        let mirror = |start: u64| if start == 0 { "Sun, 11 Oct 2026 12:00:00 GMT" } else { "Sat, 10 Oct 2026 08:30:00 GMT" };
        match range {
            // 单连接取整份文件的请求：第一次传到一半断开。
            Some((0, Some(end))) if end == len as u64 - 1 && !once.swap(true, Ordering::SeqCst) => {
                let mut reply = Reply::new("206 Partial Content", served[..len / 2].to_vec())
                    .header(format!("Content-Range: bytes 0-{end}/{len}"))
                    .header(format!("Last-Modified: {}", mirror(0)));
                (reply.chunked, reply.abort) = (true, true);
                reply
            }
            Some((start, _)) => honest(&served, range).header(format!("Last-Modified: {}", mirror(start))),
            None => honest(&served, range).header(format!("Last-Modified: {}", mirror(0))),
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(&rt, 4);
    let id = add(&engine, &server, dir.path());
    assert_eq!(settled(&engine, id), TaskStatus::Completed);
    assert!(dropped.load(Ordering::SeqCst));
    let task = engine.snapshot_one(id).unwrap();
    assert_eq!(task.segments.len(), 1);
    assert!(std::fs::read(task.path).unwrap() == *data);
    let requests = server.requests.lock().unwrap();
    assert!(requests.iter().any(|range| matches!(range, Some((start, _)) if *start == len as u64 / 2)), "{requests:?}");
}

/// 单区段、尚无进度的任务调高连接数后继续：第 0 段的请求发出后，后半段被别的连接切走并写入旧版本。
/// 迟到的第 0 段响应来自新版本，它已经不是“整个文件只来自这一个响应”，不能被采纳。
#[test]
fn a_segment_split_after_its_request_was_sent_cannot_adopt_another_version() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let len = 512 * 1024;
    let (old, new) = (Arc::new(body(len, 15)), Arc::new(body(len, 16)));
    let resumed = Arc::new(AtomicBool::new(false));
    let (v1, v2, second_run) = (old.clone(), new.clone(), resumed.clone());
    let server = serve(move |range, _| match range {
        Some((0, Some(end))) if end > 0 => {
            // 第一次运行里这个请求一直不应答，任务在没有任何进度时被暂停。
            let start = Instant::now();
            while !second_run.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(10) {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(300));
            honest(&v2, range).header("ETag: \"v2\"")
        }
        _ => honest(&v1, range).header("ETag: \"v1\""),
    });
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(&rt, 1);
    let id = add(&engine, &server, dir.path());
    wait_until("第 0 段的请求发出", || server.requests.lock().unwrap().len() == 2);
    engine.pause(id).unwrap();
    assert_eq!(settled(&engine, id), TaskStatus::Paused);
    let task = engine.snapshot_one(id).unwrap();
    assert_eq!((task.segments.len(), task.downloaded), (1, 0));

    engine.set_connections(4);
    resumed.store(true, Ordering::SeqCst);
    engine.resume(id).unwrap();
    let status = settled(&engine, id);
    assert!(matches!(&status, TaskStatus::Failed(error) if error.contains("远端文件发生了变化")), "{status:?}");
    let task = engine.snapshot_one(id).unwrap();
    assert!(task.segments.len() > 1, "后半段确实被别的连接切走");
    assert!(!task.path.exists(), "拼接出的文件不能发布");
}

#[test]
fn a_total_size_that_changes_between_segments_is_treated_as_another_version() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let data = Arc::new(body(512 * 1024, 5));
    let served = data.clone();
    let server = serve(move |range, _| match range {
        Some((start, end)) if start >= 256 * 1024 => {
            let last = end.unwrap_or(served.len() as u64 - 1);
            Reply::new("206 Partial Content", served[start as usize..=last as usize].to_vec())
                .header(format!("Content-Range: bytes {start}-{last}/{}", served.len() + 100))
        }
        _ => honest(&served, range),
    });
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(&rt, 4);
    let id = add(&engine, &server, dir.path());
    let status = settled(&engine, id);
    assert!(matches!(&status, TaskStatus::Failed(error) if error.contains("远端文件发生了变化")), "{status:?}");
    assert!(!engine.snapshot_one(id).unwrap().path.exists());
}

/// 代理或服务器返回了别的范围：数据不能写到请求的位置上。
#[test]
fn a_206_reply_for_a_different_range_is_never_written() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let data = Arc::new(body(512 * 1024, 6));
    for missing in [false, true] {
        let served = data.clone();
        let server = serve(move |range, _| match range {
            Some((start, end)) if start > 0 => {
                let last = end.unwrap_or(served.len() as u64 - 1);
                let reply = Reply::new("206 Partial Content", served[start as usize - 1..last as usize].to_vec());
                if missing {
                    reply
                } else {
                    reply.header(format!("Content-Range: bytes {}-{}/{}", start - 1, last - 1, served.len()))
                }
            }
            _ => honest(&served, range),
        });
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(&rt, 4);
        let id = add(&engine, &server, dir.path());
        let status = settled(&engine, id);
        assert!(matches!(&status, TaskStatus::Failed(error) if error.contains("数据范围")), "{status:?}");
        assert!(!engine.snapshot_one(id).unwrap().path.exists());
    }
}

#[test]
fn empty_files_download_even_when_the_range_probe_is_answered_with_416() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = serve(|range, _| match range {
        Some(_) => Reply::new("416 Range Not Satisfiable", Vec::new()).header("Content-Range: bytes */0"),
        None => Reply::new("200 OK", Vec::new()),
    });
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(&rt, 4);
    let id = add(&engine, &server, dir.path());
    assert_eq!(settled(&engine, id), TaskStatus::Completed);
    let task = engine.snapshot_one(id).unwrap();
    assert_eq!(std::fs::metadata(&task.path).unwrap().len(), 0);
    assert!(!dir.path().join("file.bin.swoop").exists());
}

/// 大小未知、不可续传：第一次传到一半出错，重试拿到的正文更短，结果不能带着上一次的尾巴。
#[test]
fn a_shorter_retry_of_an_unknown_size_download_leaves_no_stale_tail() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (first, second) = (Arc::new(body(96 * 1024, 7)), Arc::new(body(40 * 1024, 8)));
    let attempts = Arc::new(AtomicUsize::new(0));
    let (a, b, count) = (first.clone(), second.clone(), attempts.clone());
    let server = serve(move |range, _| {
        let mut reply = Reply::new("200 OK", Vec::new());
        reply.chunked = true;
        if range.is_none() {
            let attempt = count.fetch_add(1, Ordering::SeqCst);
            reply.body = if attempt == 0 { a.to_vec() } else { b.to_vec() };
            reply.abort = attempt == 0;
        }
        reply
    });
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(&rt, 4);
    let id = add(&engine, &server, dir.path());
    assert_eq!(settled(&engine, id), TaskStatus::Completed);
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    let task = engine.snapshot_one(id).unwrap();
    assert_eq!(task.total, Some(second.len() as u64));
    assert!(std::fs::read(task.path).unwrap() == *second);
}

/// 预分配没做完（磁盘满、文件系统不支持大文件，或预分配前进程退出）留下的短文件，腾出空间后可以直接继续。
#[test]
fn a_part_file_shorter_than_the_total_but_holding_all_recorded_bytes_resumes() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let data = Arc::new(body(1024 * 1024, 9));
    let served = data.clone();
    let slow = Arc::new(AtomicBool::new(true));
    let pace = slow.clone();
    let server = serve(move |range, _| {
        let mut reply = honest(&served, range).header("ETag: \"stable\"");
        if pace.load(Ordering::SeqCst) {
            reply.pace = Duration::from_millis(25);
        }
        reply
    });
    for crash_before_preallocation in [false, true] {
        slow.store(true, Ordering::SeqCst);
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("state.db")).unwrap());
        let first = stored_engine(&rt, 4, &store);
        let id = add(&first, &server, dir.path());
        wait_until("产生进度", || first.snapshot_one(id).unwrap().downloaded > 64 * 1024);
        first.pause(id).unwrap();
        assert_eq!(settled(&first, id), TaskStatus::Paused);
        drop(first);
        let part = dir.path().join("file.bin.swoop");
        let mut record = store.load_tasks().unwrap().remove(0);
        if crash_before_preallocation {
            // 区段已规划并落盘，文件还是刚创建时的空文件。
            for segment in &mut record.segments.segments {
                segment.pos = 0;
                segment.state = swoop_core::segment::SegmentState::Pending;
            }
            record.downloaded = 0;
            store.save_task(&record).unwrap();
        }
        let written =
            record.segments.segments.iter().filter(|s| s.pos > 0).map(|s| s.start + s.pos).max().unwrap_or(0);
        assert!(written < data.len() as u64);
        std::fs::OpenOptions::new().write(true).open(&part).unwrap().set_len(written).unwrap();
        slow.store(false, Ordering::SeqCst);
        let second = stored_engine(&rt, 4, &store);
        second.load(false).unwrap();
        second.resume(id).unwrap();
        assert_eq!(settled(&second, id), TaskStatus::Completed);
        assert!(std::fs::read(dir.path().join("file.bin")).unwrap() == *data);
    }
}

/// Windows：下载中的临时文件是稀疏文件（各区段从高位写入不必先补零），交给用户的是普通文件。
#[cfg(windows)]
#[test]
fn part_files_are_sparse_while_downloading_and_ordinary_once_published() {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_SPARSE_FILE: u32 = 0x200;
    let rt = tokio::runtime::Runtime::new().unwrap();
    let data = Arc::new(body(1024 * 1024, 12));
    let served = data.clone();
    let server = serve(move |range, _| {
        let mut reply = honest(&served, range);
        if range != Some((0, Some(0))) {
            reply.pace = Duration::from_millis(20);
        }
        reply
    });
    let dir = tempfile::tempdir().unwrap();
    // FAT32、exFAT 等卷不支持稀疏文件，引擎在那里退回普通预分配，下载中的属性无从验证。
    let probe = dir.path().join("probe");
    std::fs::write(&probe, b"").unwrap();
    let sparse_supported = std::process::Command::new("fsutil")
        .args(["sparse", "setflag"])
        .arg(&probe)
        .output()
        .is_ok_and(|output| output.status.success());
    std::fs::remove_file(&probe).unwrap();
    let engine = engine(&rt, 4);
    let id = add(&engine, &server, dir.path());
    wait_until("产生进度", || engine.snapshot_one(id).unwrap().downloaded > 64 * 1024);
    if sparse_supported {
        let part = std::fs::metadata(dir.path().join("file.bin.swoop")).unwrap();
        assert_eq!(part.len(), data.len() as u64);
        assert_ne!(part.file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE, 0);
    }
    assert_eq!(settled(&engine, id), TaskStatus::Completed);
    let target = dir.path().join("file.bin");
    assert_eq!(std::fs::metadata(&target).unwrap().file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE, 0);
    assert!(std::fs::read(target).unwrap() == *data);
}

/// Windows：稀疏文件的预分配不占空间，放不下的下载要在开始时就失败，而不是写满磁盘之后。
#[cfg(windows)]
#[test]
fn a_download_larger_than_the_free_space_fails_before_any_data_is_requested() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    // 8 TiB：小于 NTFS 的单文件上限（稀疏预分配本身会成功），大于测试机的可用空间。
    const SIZE: u64 = 1 << 43;
    let server = serve(|range, _| match range {
        Some((0, Some(0))) => {
            Reply::new("206 Partial Content", vec![0]).header(format!("Content-Range: bytes 0-0/{SIZE}"))
        }
        _ => Reply::new("500 Internal Server Error", Vec::new()),
    });
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(&rt, 4);
    let id = add(&engine, &server, dir.path());
    let status = settled(&engine, id);
    assert!(matches!(&status, TaskStatus::Failed(error) if error.contains("磁盘空间")), "{status:?}");
    assert_eq!(server.requests.lock().unwrap().len(), 1, "只有探测请求");
    assert_eq!(std::fs::metadata(dir.path().join("file.bin.swoop")).unwrap().len(), 0);
}

/// Windows：下载完成的文件带“来自互联网”标记，同步替换后的新文件也带；关掉选项后不再写，选项会持久化。
#[cfg(windows)]
#[test]
fn finished_downloads_carry_the_internet_zone_mark_unless_it_is_turned_off() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (old, new) = (Arc::new(body(96 * 1024, 13)), Arc::new(body(96 * 1024, 14)));
    let updated = Arc::new(AtomicBool::new(false));
    let (v1, v2, switch) = (old.clone(), new.clone(), updated.clone());
    let server = serve(move |range, _| honest(if switch.load(Ordering::SeqCst) { &v2 } else { &v1 }, range));
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&dir.path().join("state.db")).unwrap());
    let zone = |name: &str| std::fs::read_to_string(format!("{}:Zone.Identifier", dir.path().join(name).display()));
    let named = |name: &str| AddOptions {
        url: server.url.replace("http://", "http://user:secret@"),
        dir: dir.path().into(),
        file_name: Some(name.into()),
        headers: vec![("Referer".into(), "https://me:pw@example.com/page#top".into())],
        ..Default::default()
    };
    let expected =
        format!("[ZoneTransfer]\r\nZoneId=3\r\nReferrerUrl=https://example.com/page\r\nHostUrl={}\r\n", server.url);
    {
        let engine = stored_engine(&rt, 4, &store);
        assert!(engine.mark_of_the_web());
        let id = engine.add(named("marked.bin")).unwrap();
        assert_eq!(settled(&engine, id), TaskStatus::Completed);
        assert_eq!(zone("marked.bin").unwrap(), expected);
        assert!(std::fs::read(dir.path().join("marked.bin")).unwrap() == *old);

        updated.store(true, Ordering::SeqCst);
        engine.sync_queue(swoop_core::MAIN_QUEUE_ID).unwrap();
        wait_until("同步替换", || std::fs::read(dir.path().join("marked.bin")).is_ok_and(|bytes| bytes == *new));
        assert_eq!(settled(&engine, id), TaskStatus::Completed);
        assert_eq!(zone("marked.bin").unwrap(), expected, "替换后的新文件同样带标记");

        engine.set_mark_of_the_web(false).unwrap();
        let id = engine.add(named("plain.bin")).unwrap();
        assert_eq!(settled(&engine, id), TaskStatus::Completed);
        assert_eq!(zone("plain.bin").unwrap_err().kind(), std::io::ErrorKind::NotFound);
    }
    assert!(!stored_engine(&rt, 4, &store).mark_of_the_web(), "选项随数据库保存");
}

/// 关闭“自动续传”只影响上次正在下载的任务；停着等定时启动的队列，成员仍要随队列启动。
#[test]
fn without_auto_resume_tasks_waiting_in_a_stopped_queue_still_start_with_their_queue() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let data = Arc::new(body(512 * 1024, 10));
    let served = data.clone();
    let server = serve(move |range, _| {
        let mut reply = honest(&served, range);
        reply.pace = Duration::from_millis(10);
        reply
    });
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&dir.path().join("state.db")).unwrap());
    let named = |name: &str| AddOptions {
        url: server.url.clone(),
        dir: dir.path().into(),
        file_name: Some(name.into()),
        ..Default::default()
    };
    let (queue, waiting) = {
        let engine = stored_engine(&rt, 1, &store);
        let queue = engine.create_queue("夜间", 1).unwrap();
        (queue, [engine.enqueue(named("a.bin"), queue).unwrap(), engine.enqueue(named("b.bin"), queue).unwrap()])
    };
    // 主队列（运行中）里上次退出时正在下载的任务。
    let active = store.insert_task(&record(&server.url, TaskStatus::Downloading, None)).unwrap();
    let engine = stored_engine(&rt, 1, &store);
    assert_eq!(engine.load(false).unwrap(), 3);
    assert_eq!(engine.snapshot_one(active).unwrap().status, TaskStatus::Paused);
    for id in waiting {
        assert_eq!(engine.snapshot_one(id).unwrap().status, TaskStatus::Queued);
    }
    std::thread::sleep(Duration::from_millis(300));
    assert!(server.requests.lock().unwrap().is_empty(), "队列未启动前不得发起请求");
    engine.start_queue(queue).unwrap();
    for (id, name) in waiting.into_iter().zip(["a.bin", "b.bin"]) {
        wait_until("队列成员完成", || engine.snapshot_one(id).unwrap().status == TaskStatus::Completed);
        assert!(std::fs::read(dir.path().join(name)).unwrap() == *data);
    }
    assert_eq!(engine.snapshot_one(active).unwrap().status, TaskStatus::Paused);
}

/// 界面隐藏时约每秒才读一次事件。近百个任务同时下载的这段时间里，完成事件一条都不能被挤掉。
#[test]
fn a_slow_subscriber_receives_every_completion_while_many_tasks_download() {
    use swoop_core::{Event, MAIN_QUEUE_ID};
    let rt = tokio::runtime::Runtime::new().unwrap();
    let data = Arc::new(body(48 * 1024, 11));
    let served = data.clone();
    let server = serve(move |range, _| {
        let mut reply = honest(&served, range);
        if range != Some((0, Some(0))) {
            reply.pace = Duration::from_millis(400);
        }
        reply
    });
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(&rt, 1);
    let mut events = engine.subscribe();
    let queues = [MAIN_QUEUE_ID, engine.create_queue("二", 32).unwrap(), engine.create_queue("三", 32).unwrap()];
    for queue in queues {
        engine.set_queue_concurrency(queue, 32).unwrap();
        engine.start_queue(queue).unwrap();
    }
    let ids: Vec<TaskId> = (0..96)
        .map(|i| {
            let options = AddOptions {
                url: server.url.clone(),
                dir: dir.path().into(),
                file_name: Some(format!("{i}.bin")),
                ..Default::default()
            };
            engine.enqueue(options, queues[i % 3]).unwrap()
        })
        .collect();
    wait_until("全部任务完成", || {
        ids.iter().all(|id| engine.snapshot_one(*id).unwrap().status == TaskStatus::Completed)
    });
    let mut completed = std::collections::BTreeSet::new();
    loop {
        match events.try_recv() {
            Ok(Event::Completed(id)) => {
                completed.insert(id);
            }
            Ok(_) => {}
            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
            Err(error) => panic!("事件被挤掉: {error:?}"),
        }
    }
    assert_eq!(completed.len(), ids.len());
}

fn record(url: &str, status: TaskStatus, ftp_options: Option<FtpTaskOptions>) -> TaskRecord {
    TaskRecord {
        id: TaskId(0),
        url: url.into(),
        dir: std::env::temp_dir(),
        file_name: "file.bin".into(),
        user_named: false,
        total: None,
        resumable: false,
        etag: None,
        status,
        segments: Default::default(),
        downloaded: 0,
        created_at: 0,
        completed_at: None,
        headers: Vec::new(),
        browser_source: Default::default(),
        description: String::new(),
        speed_limit: 0,
        source_changed: false,
        sync_state: Default::default(),
        ftp_options,
        part_file: false,
        route_base: None,
        sha256: None,
    }
}

#[test]
fn one_invalid_ftp_record_is_marked_failed_and_the_rest_of_the_history_loads() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let store = Arc::new(Store::in_memory().unwrap());
    let invalid = FtpTaskOptions { username: Some(String::new()), ..Default::default() };
    let before = store.insert_task(&record("http://127.0.0.1:9/a.bin", TaskStatus::Paused, None)).unwrap();
    let broken = store.insert_task(&record("ftp://127.0.0.1/b.bin", TaskStatus::Paused, Some(invalid.clone()))).unwrap();
    let finished = store.insert_task(&record("ftp://127.0.0.1/c.bin", TaskStatus::Completed, Some(invalid))).unwrap();
    let after = store.insert_task(&record("http://127.0.0.1:9/d.bin", TaskStatus::Paused, None)).unwrap();
    let engine = stored_engine(&rt, 1, &store);
    assert_eq!(engine.load(false).unwrap(), 4);
    let status = |id| engine.snapshot_one(id).unwrap().status;
    assert_eq!(status(before), TaskStatus::Paused);
    assert_eq!(status(after), TaskStatus::Paused);
    assert_eq!(status(finished), TaskStatus::Completed, "已完成的历史不因配置校验变成失败");
    assert!(matches!(status(broken), TaskStatus::Failed(error) if error.contains("FTP 任务配置无效")));
}
