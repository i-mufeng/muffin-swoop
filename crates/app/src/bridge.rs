//! 浏览器桥接：只绑 127.0.0.1 的本地 HTTP 服务，接收浏览器扩展交来的下载。
//!
//! 协议与安全边界见 `docs/browser-extension.md`。扩展只看 HTTP 状态：200 表示 Swoop 已接手，
//! 浏览器取消自己的下载；其它一律回退给浏览器继续。

use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{CONTENT_TYPE, HOST, HeaderValue, ORIGIN};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use serde_json::json;
use swoop_core::{AddOptions, Engine, TaskId, TaskSnapshot, TaskStatus};

use crate::aria2_rpc::protocol::{Action, AddUri, Backend, Download};
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

pub const DEFAULT_PORT: u16 = 51230;
const MAX_BODY: usize = 64 * 1024;
/// 接管前的探测上限；扩展那边在等，超时就让浏览器自己下
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// 单连接总时长上限（含探测）
const CONN_TIMEOUT: Duration = Duration::from_secs(15);
/// 询问模式下探测超过这么久还没结束，就先弹出新建对话框
const ASK_GRACE: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BridgeMode {
    /// 探测成功直接加入队列，弹吐司
    #[default]
    Silent,
    /// 探测成功后弹出预填好的新建对话框
    Ask,
}

impl BridgeMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "silent" => Some(Self::Silent),
            "ask" => Some(Self::Ask),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Silent => "silent",
            Self::Ask => "ask",
        }
    }
}

pub enum BridgeEvent {
    /// Authenticated local instance/CLI activation (never a browser endpoint).
    Show,
    Control(crate::instance::ControlRequest),
    Media {
        source: swoop_media::MediaSource,
    },
    RpcAsk(RpcAsk),
    /// 静默模式：任务已加入引擎
    Added {
        id: TaskId,
        file_name: String,
        rpc: bool,
    },
    /// 询问模式：开始探测前先让 UI 弹出新建对话框，文件信息稍后由 `Ask` / `AskWithdrawn` 补上
    AskPending {
        token: u64,
        url: String,
        headers: Vec<(String, String)>,
    },
    /// 询问模式：探测成功，对话框补上文件名和大小
    Ask {
        token: u64,
        file_name: String,
        size: Option<u64>,
    },
    /// 询问模式：探测失败或不是同一份文件，交回浏览器下载，对话框撤下这条链接
    AskWithdrawn {
        token: u64,
        reason: String,
    },
}

pub struct RpcAsk {
    pub options: AddOptions,
    pub size: Option<u64>,
    pub reply: tokio::sync::oneshot::Sender<TaskId>,
}

pub struct RpcBackend {
    shared: Arc<Shared>,
    removed: Mutex<RemovedHistory>,
}

#[derive(Default)]
struct RemovedHistory {
    tasks: std::collections::VecDeque<TaskSnapshot>,
    evicted: u64,
}

impl Backend for RpcBackend {
    async fn add_uri(&self, request: AddUri) -> Result<TaskId, String> {
        receive_file(&self.shared, request, Source::Rpc).await?.id.ok_or_else(|| "Download cancelled".into())
    }

    fn snapshots(&self) -> Vec<Download> {
        let removed = self.removed.lock().unwrap();
        self.shared
            .engine
            .snapshot()
            .into_iter()
            .map(Download::from)
            .chain(removed.tasks.iter().cloned().map(|task| Download { task, removed: true }))
            .collect()
    }

    fn snapshot(&self, id: TaskId) -> Option<Download> {
        let removed = self.removed.lock().unwrap();
        self.shared.engine.snapshot_one(id).map(Download::from).or_else(|| {
            removed.tasks.iter().find(|task| task.id == id).cloned().map(|task| Download { task, removed: true })
        })
    }

    fn waiting_order(&self) -> Vec<TaskId> {
        self.shared.engine.queues().into_iter().flat_map(|queue| queue.task_ids).collect()
    }

    fn evicted_results(&self) -> u64 {
        self.removed.lock().unwrap().evicted
    }

    fn control(&self, id: TaskId, action: Action) -> Result<(), String> {
        let engine = &self.shared.engine;
        let mut task = engine.snapshot_one(id).ok_or("GID not found")?;
        let result = match action {
            Action::Pause if task.status.is_active() => engine.pause(id),
            Action::Unpause if task.status == TaskStatus::Paused => engine.resume(id),
            Action::Remove if !matches!(task.status, TaskStatus::Completed | TaskStatus::Failed(_)) => {
                let mut removed = self.removed.lock().unwrap();
                engine.remove(id, false).map_err(|error| error.to_string())?;
                task.completed_at = Some(SystemTime::now());
                task.speed_bps = 0.0;
                task.active_connections = 0;
                task.segments = Vec::new();
                if removed.tasks.len() == 1000 {
                    removed.tasks.pop_front();
                    removed.evicted += 1;
                }
                removed.tasks.push_back(task);
                Ok(())
            }
            _ => return Err("Operation unavailable for current download status".into()),
        };
        result.map_err(|error| error.to_string())
    }
}

/// UI 线程与服务共享的状态
struct Shared {
    engine: Arc<Engine>,
    mode: Mutex<BridgeMode>,
    dir: Mutex<PathBuf>,
    categories: Mutex<crate::categories::Categories>,
    last_ping: Mutex<Option<SystemTime>>,
    /// 询问模式下每次交接的编号，对应 `AskPending` 与随后的 `Ask` / `AskWithdrawn`
    next_token: AtomicU64,
    events: mpsc::Sender<BridgeEvent>,
    /// 有新事件时唤醒 UI（egui 空闲时不会自己重绘）
    wake: Box<dyn Fn() + Send + Sync>,
}

impl Shared {
    fn emit(&self, ev: BridgeEvent) {
        let _ = self.events.send(ev);
        (self.wake)();
    }
}

/// 已通知 UI 弹出对话框、还没给出结果的一次询问；连接超时等提前中断时补发 `AskWithdrawn`，
/// 对话框不会一直停在"正在获取文件信息"
struct PendingAsk<'a> {
    shared: &'a Shared,
    token: u64,
    settled: bool,
}

impl<'a> PendingAsk<'a> {
    fn begin(shared: &'a Shared, url: &str, headers: &[(String, String)]) -> Self {
        let token = shared.next_token.fetch_add(1, Ordering::Relaxed);
        shared.emit(BridgeEvent::AskPending { token, url: url.to_string(), headers: headers.to_vec() });
        Self { shared, token, settled: false }
    }

    fn resolve(mut self, file_name: String, size: Option<u64>) {
        self.settled = true;
        self.shared.emit(BridgeEvent::Ask { token: self.token, file_name, size });
    }

    fn withdraw(mut self, reason: &str) {
        self.settled = true;
        self.shared.emit(BridgeEvent::AskWithdrawn { token: self.token, reason: reason.to_string() });
    }
}

impl Drop for PendingAsk<'_> {
    fn drop(&mut self) {
        if !self.settled {
            self.shared.emit(BridgeEvent::AskWithdrawn {
                token: self.token,
                reason: swoop_i18n::tr!("浏览器已断开连接").into(),
            });
        }
    }
}

struct Running {
    port: u16,
    cancel: CancellationToken,
}

pub struct Bridge {
    handle: Handle,
    shared: Arc<Shared>,
    events: mpsc::Receiver<BridgeEvent>,
    running: Option<Running>,
}

impl Bridge {
    pub fn new(
        handle: Handle,
        engine: Arc<Engine>,
        mode: BridgeMode,
        dir: PathBuf,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared {
            engine,
            mode: Mutex::new(mode),
            dir: Mutex::new(dir),
            categories: Mutex::new(crate::categories::Categories::default()),
            last_ping: Mutex::new(None),
            next_token: AtomicU64::new(1),
            events: tx,
            wake: Box::new(wake),
        });
        Self { handle, shared, events: rx, running: None }
    }

    /// 在指定端口启动（已在运行则先停掉），返回实际端口；端口被占用等错误返回可读文本。
    /// 绑定在调用线程同步完成，所以失败能立刻反馈给 UI。
    pub fn start(&mut self, port: u16) -> Result<u16, String> {
        self.stop();
        let std_listener = std::net::TcpListener::bind(("127.0.0.1", port)).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AddrInUse {
                swoop_i18n::trf!("端口 {port} 已被占用")
            } else {
                swoop_i18n::trf!("端口 {port}：{e}")
            }
        })?;
        std_listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let port = std_listener.local_addr().map_err(|e| e.to_string())?.port();
        let listener = {
            let _guard = self.handle.enter();
            tokio::net::TcpListener::from_std(std_listener).map_err(|e| e.to_string())?
        };
        let cancel = CancellationToken::new();
        self.handle.spawn(serve(listener, port, self.shared.clone(), cancel.clone()));
        tracing::info!(port, "浏览器桥接已启动");
        self.running = Some(Running { port, cancel });
        Ok(port)
    }

    pub fn stop(&mut self) {
        if let Some(r) = self.running.take() {
            r.cancel.cancel();
            tracing::info!(port = r.port, "浏览器桥接已停止");
        }
    }

    pub fn port(&self) -> Option<u16> {
        self.running.as_ref().map(|r| r.port)
    }

    pub fn rpc_backend(&self) -> RpcBackend {
        RpcBackend { shared: self.shared.clone(), removed: Mutex::default() }
    }

    pub fn set_mode(&self, mode: BridgeMode) {
        *self.shared.mode.lock().unwrap() = mode;
    }

    pub fn set_dir(&self, dir: PathBuf) {
        *self.shared.dir.lock().unwrap() = dir;
    }

    pub fn set_categories(&self, categories: crate::categories::Categories) {
        *self.shared.categories.lock().unwrap() = categories;
    }

    /// 最近一次扩展心跳的时间
    pub fn last_ping(&self) -> Option<SystemTime> {
        *self.shared.last_ping.lock().unwrap()
    }

    pub fn try_recv(&self) -> Option<BridgeEvent> {
        self.events.try_recv().ok()
    }

    pub fn activation_callback(&self) -> crate::instance::Activate {
        let shared = self.shared.clone();
        Arc::new(move || {
            let delivered = shared.events.send(BridgeEvent::Show).is_ok();
            (shared.wake)();
            delivered
        })
    }

    pub fn control_callback(&self) -> crate::instance::DesktopControl {
        let shared = self.shared.clone();
        Arc::new(move |request| {
            let delivered = shared.events.send(BridgeEvent::Control(request)).is_ok();
            (shared.wake)();
            delivered
        })
    }

    pub fn directory_callback(&self) -> crate::instance::DefaultDirectory {
        let shared = self.shared.clone();
        Arc::new(move |url, name| {
            let directory = shared.dir.lock().unwrap().clone();
            shared.categories.lock().unwrap().target(&directory, url, name)
        })
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn serve(listener: tokio::net::TcpListener, port: u16, shared: Arc<Shared>, cancel: CancellationToken) {
    loop {
        let stream = tokio::select! {
            _ = cancel.cancelled() => return,
            r = listener.accept() => match r {
                Ok((stream, _)) => stream,
                Err(e) => {
                    // 文件描述符耗尽等：稍等再试，避免空转
                    tracing::warn!("桥接 accept 失败: {e}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
            },
        };
        let shared = shared.clone();
        tokio::spawn(async move {
            let svc = service_fn(move |req| handle(shared.clone(), port, req));
            let conn = http1::Builder::new().serve_connection(TokioIo::new(stream), svc);
            let _ = tokio::time::timeout(CONN_TIMEOUT, conn).await;
        });
    }
}

/// 防 DNS rebinding 与网页跨站调用：Host 必须是回环名 + 本端口；
/// Origin 只允许缺省（本机脚本）或扩展页，网页的 http(s) / null 来源一律拒绝。
fn authorize(host: Option<&str>, origin: Option<&str>, port: u16) -> Result<(), &'static str> {
    let host = host.ok_or(swoop_i18n::tr!("缺少 Host"))?;
    let (name, host_port) = match host.rsplit_once(':') {
        Some((n, p)) => (n, p.parse::<u16>().ok()),
        None => (host, Some(80)),
    };
    if !matches!(name, "127.0.0.1" | "localhost") || host_port != Some(port) {
        return Err(swoop_i18n::tr!("Host 不是本机地址"));
    }
    match origin {
        None => Ok(()),
        Some(o) if o.starts_with("chrome-extension://") || o.starts_with("moz-extension://") => Ok(()),
        Some(_) => Err(swoop_i18n::tr!("不接受网页来源的请求")),
    }
}

async fn handle(shared: Arc<Shared>, port: u16, req: Request<Incoming>) -> Result<Response<Full<Bytes>>, Infallible> {
    let header = |name| req.headers().get(name).and_then(|v: &HeaderValue| v.to_str().ok());
    if let Err(reason) = authorize(header(HOST), header(ORIGIN), port) {
        tracing::warn!(host = ?header(HOST), origin = ?header(ORIGIN), "拒绝桥接请求: {reason}");
        return Ok(error(StatusCode::FORBIDDEN, reason));
    }
    let resp = match (req.method(), req.uri().path()) {
        (&Method::GET, "/ping") => {
            *shared.last_ping.lock().unwrap() = Some(SystemTime::now());
            reply(
                StatusCode::OK,
                json!({ "app": "swoop", "version": env!("CARGO_PKG_VERSION"), "media_handoff": true }),
            )
        }
        (&Method::POST, "/tasks") => post_task(&shared, req).await,
        (_, "/ping" | "/tasks") => error(StatusCode::METHOD_NOT_ALLOWED, swoop_i18n::tr!("不支持的方法")),
        _ => error(StatusCode::NOT_FOUND, swoop_i18n::tr!("未知路径")),
    };
    Ok(resp)
}

#[derive(Deserialize)]
struct TaskRequest {
    url: String,
    #[serde(default)]
    referrer: Option<String>,
    #[serde(default)]
    headers: Vec<(String, String)>,
    /// 浏览器看到的 MIME 与大小（来自 downloads 事件）；有就用来核对重新探测的结果
    #[serde(default)]
    mime: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    media: Option<MediaFormat>,
    /// 下载跳转到的其他域名及其 Cookie：`[[origin, cookie], …]`，见 `swoop_core::network::REDIRECT_COOKIE`
    #[serde(default)]
    redirect_cookies: Vec<(String, String)>,
    // suggested_name：协议里有，但 onCreated 时浏览器通常还没定文件名，v0.3 以探测结果为准
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum MediaFormat {
    Hls,
    Dash,
}

/// 只接受 HTTP(S) 的其他源和不含控制字符的 Cookie，规范成 `<origin> <cookie>` 的内部头
fn redirect_cookie_headers(url: &str, cookies: &[(String, String)]) -> Vec<(String, String)> {
    let own = url::Url::parse(url).map(|u| u.origin().ascii_serialization()).ok();
    cookies
        .iter()
        .filter_map(|(origin, cookie)| {
            let parsed = url::Url::parse(origin).ok().filter(|u| matches!(u.scheme(), "http" | "https"))?;
            let origin = parsed.origin().ascii_serialization();
            let cookie = cookie.trim();
            let valid = !cookie.is_empty() && !cookie.chars().any(char::is_control);
            (valid && own.as_deref() != Some(origin.as_str()))
                .then(|| (swoop_core::network::REDIRECT_COOKIE.to_string(), format!("{origin} {cookie}")))
        })
        .take(8)
        .collect()
}

/// 浏览器那次下载可能是 POST 表单或一次性链接，Swoop 用 GET 重新请求拿到的未必是同一个东西。
/// 拿到网页而浏览器下的不是网页、或大小对不上，就判定不是同一份文件，交回浏览器。
fn mismatch(expected_mime: Option<&str>, expected_size: Option<u64>, info: &swoop_core::ProbeInfo) -> Option<String> {
    let got_html = info.content_type.as_deref().is_some_and(|m| m == "text/html");
    let want_html = expected_mime.is_some_and(|m| m.to_ascii_lowercase().starts_with("text/html"));
    if expected_mime.is_some_and(|m| !m.is_empty()) && got_html && !want_html {
        return Some(swoop_i18n::tr!("链接返回的是网页而不是文件（可能需要登录或是表单提交）").into());
    }
    match (expected_size.filter(|s| *s > 0), info.size) {
        (Some(want), Some(got)) if want != got => {
            Some(swoop_i18n::trf!("文件大小不一致：浏览器 {want} 字节，Swoop 探测到 {got} 字节"))
        }
        _ => None,
    }
}

async fn post_task(shared: &Shared, req: Request<Incoming>) -> Response<Full<Bytes>> {
    // 要求 JSON：网页的"简单请求"（text/plain 表单）无法带这个类型，多一道防线
    let is_json = req
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    if !is_json {
        return error(StatusCode::UNSUPPORTED_MEDIA_TYPE, swoop_i18n::tr!("需要 application/json"));
    }
    let body = match Limited::new(req.into_body(), MAX_BODY).collect().await {
        Ok(b) => b.to_bytes(),
        Err(_) => return error(StatusCode::PAYLOAD_TOO_LARGE, swoop_i18n::tr!("请求体过大或读取失败")),
    };
    let task: TaskRequest = match serde_json::from_slice(&body) {
        Ok(t) => t,
        Err(e) => return error(StatusCode::BAD_REQUEST, &swoop_i18n::trf!("请求体无效：{e}")),
    };

    let mut headers = task.headers;
    if let Some(r) = task.referrer.filter(|r| !r.is_empty())
        && !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("referer"))
    {
        headers.push(("Referer".into(), r));
    }

    if task.media.is_some() {
        let source = swoop_media::MediaSource { url: task.url, headers };
        if let Err(reason) = source.validate() {
            return error(StatusCode::UNPROCESSABLE_ENTITY, &reason.to_string());
        }
        let name = crate::ui::media::suggested_name(&source.url);
        shared.emit(BridgeEvent::Media { source });
        return reply(StatusCode::OK, json!({ "id": null, "file_name": name, "size": null }));
    }
    headers.extend(redirect_cookie_headers(&task.url, &task.redirect_cookies));
    let request = AddUri { url: task.url, headers, out: None, dir: None };
    match receive_file(shared, request, Source::Browser { mime: task.mime, size: task.size }).await {
        Ok(file) => {
            reply(StatusCode::OK, json!({ "id": file.id.map(|id| id.0), "file_name": file.name, "size": file.size }))
        }
        Err(reason) => error(StatusCode::UNPROCESSABLE_ENTITY, &reason),
    }
}

enum Source {
    Browser { mime: Option<String>, size: Option<u64> },
    Rpc,
}

struct ReceivedFile {
    id: Option<TaskId>,
    name: String,
    size: Option<u64>,
}

async fn receive_file(shared: &Shared, request: AddUri, source: Source) -> Result<ReceivedFile, String> {
    let AddUri { url, headers, dir, out } = request;
    let mode = *shared.mode.lock().unwrap();
    let browser_ask = mode == BridgeMode::Ask && matches!(source, Source::Browser { .. });
    let started = Instant::now();
    let (pending, probed) = {
        let mut probe = std::pin::pin!(tokio::time::timeout(PROBE_TIMEOUT, shared.engine.probe_url(&url, &headers)));
        // 探测要再请求一次服务器，可能要好几秒；询问模式下没能马上结束就先把对话框弹出来，用户不必干等。
        // 链接或请求头不合法会立刻失败，这种不弹，免得对话框一闪而过
        let early = if browser_ask { tokio::time::timeout(ASK_GRACE, &mut probe).await.ok() } else { None };
        let pending =
            (browser_ask && matches!(early, None | Some(Ok(Ok(_))))).then(|| PendingAsk::begin(shared, &url, &headers));
        let probed = match early {
            Some(probed) => probed,
            None => probe.await,
        };
        (pending, probed)
    };
    tracing::info!(elapsed_ms = started.elapsed().as_millis() as u64, "下载探测结束");
    let checked = match probed {
        Ok(Ok(info)) => {
            if let Source::Browser { mime, size } = &source
                && let Some(reason) = mismatch(mime.as_deref(), *size, &info)
            {
                Err(reason)
            } else {
                Ok(info)
            }
        }
        Ok(Err(e)) => Err(swoop_i18n::trf!("探测失败：{e}")),
        Err(_) => Err(swoop_i18n::tr!("探测超时").to_string()),
    };
    let info = match checked {
        Ok(info) => info,
        Err(reason) => {
            if let Some(pending) = pending {
                pending.withdraw(&reason);
            }
            return Err(reason);
        }
    };

    let name = out.as_ref().unwrap_or(&info.file_name).clone();
    let size = info.size;
    if let Some(pending) = pending {
        pending.resolve(name.clone(), size);
        return Ok(ReceivedFile { id: None, name, size });
    }
    let dir = dir.unwrap_or_else(|| {
        let base = shared.dir.lock().unwrap().clone();
        shared.categories.lock().unwrap().target(&base, &url, Some(&name))
    });
    let mut options = AddOptions { url, dir, file_name: out, headers };
    let id = match mode {
        BridgeMode::Silent => {
            let id = shared.engine.add_probed(options, info).map_err(|e| e.to_string())?;
            shared.emit(BridgeEvent::Added { id, file_name: name.clone(), rpc: matches!(source, Source::Rpc) });
            id
        }
        BridgeMode::Ask => {
            options.file_name = Some(name.clone());
            let (reply, answer) = tokio::sync::oneshot::channel();
            shared.emit(BridgeEvent::RpcAsk(RpcAsk { options, size, reply }));
            answer.await.map_err(|_| "Download cancelled".to_string())?
        }
    };
    Ok(ReceivedFile { id: Some(id), name, size })
}

fn reply(status: StatusCode, body: serde_json::Value) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json; charset=utf-8")
        .body(Full::new(Bytes::from(body.to_string())))
        .expect(swoop_i18n::tr!("静态响应头"))
}

fn error(status: StatusCode, msg: &str) -> Response<Full<Bytes>> {
    reply(status, json!({ "error": msg }))
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::time::Instant;

    use swoop_core::{Config, TaskStatus};

    use super::*;

    #[test]
    fn redirect_cookies_are_scoped_and_validated() {
        let cookies = vec![
            ("https://edelivery.oracle.com/akam/x.zip?a=1".to_string(), "s=1".to_string()),
            ("https://download.oracle.com/".to_string(), "same=1".to_string()),
            ("ftp://x.example/".to_string(), "f=1".to_string()),
            ("https://bad.example/".to_string(), "a=1\r\nX: y".to_string()),
        ];
        let headers = redirect_cookie_headers("https://download.oracle.com/otn/jdk.zip", &cookies);
        assert_eq!(
            headers,
            vec![(swoop_core::network::REDIRECT_COOKIE.into(), "https://edelivery.oracle.com s=1".into())]
        );
    }

    #[test]
    fn authorize_rules() {
        let p = 51230;
        assert!(authorize(Some("127.0.0.1:51230"), None, p).is_ok());
        assert!(authorize(Some("localhost:51230"), Some("chrome-extension://abc"), p).is_ok());
        assert!(authorize(Some("localhost:51230"), Some("moz-extension://abc"), p).is_ok());
        assert!(authorize(None, None, p).is_err());
        assert!(authorize(Some("evil.com:51230"), None, p).is_err(), "DNS rebinding");
        assert!(authorize(Some("127.0.0.1:8080"), None, p).is_err());
        assert!(authorize(Some("127.0.0.1"), None, p).is_err());
        assert!(authorize(Some("127.0.0.1:51230"), Some("https://evil.com"), p).is_err());
        assert!(authorize(Some("127.0.0.1:51230"), Some("null"), p).is_err());
    }

    #[test]
    fn mismatch_rules() {
        let info = |ct: Option<&str>, size: Option<u64>| swoop_core::ProbeInfo {
            final_url: "http://a/b".parse().unwrap(),
            file_name: "b".into(),
            size,
            resumable: false,
            etag: None,
            last_modified: None,
            content_type: ct.map(str::to_string),
        };
        let html = info(Some("text/html"), Some(100));
        assert!(mismatch(Some("application/pdf"), None, &html).is_some());
        assert!(mismatch(Some("text/html; charset=utf-8"), None, &html).is_none(), "本来就是网页");
        assert!(mismatch(None, None, &html).is_none(), "右键菜单没有 MIME，信任用户");
        assert!(mismatch(Some("application/zip"), Some(99), &info(Some("application/zip"), Some(100))).is_some());
        assert!(mismatch(Some("application/zip"), Some(100), &info(Some("application/zip"), Some(100))).is_none());
        assert!(mismatch(Some("application/zip"), Some(100), &info(None, None)).is_none(), "大小未知不拦");
        assert!(mismatch(Some(""), Some(0), &html).is_none());
    }

    #[test]
    fn mode_round_trip() {
        for m in [BridgeMode::Silent, BridgeMode::Ask] {
            assert_eq!(BridgeMode::parse(m.as_str()), Some(m));
        }
        assert_eq!(BridgeMode::parse("x"), None);
    }

    /// 只认 `cookie: token=1` 的最小文件服务器，返回文件 URL
    fn file_server(body: &'static [u8]) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/f/report.pdf", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let (mut line, mut authed) = (String::new(), false);
                    while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                        authed |= line.eq_ignore_ascii_case("cookie: token=1\r\n");
                        line.clear();
                    }
                    let head = if authed {
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())
                    } else {
                        "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
                    };
                    let _ = stream.write_all(head.as_bytes());
                    if authed {
                        let _ = stream.write_all(body);
                    }
                });
            }
        });
        url
    }

    struct Fixture {
        rt: tokio::runtime::Runtime,
        engine: Arc<Engine>,
        bridge: Bridge,
        base: String,
        dir: tempfile::TempDir,
    }

    fn fixture(mode: BridgeMode) -> Fixture {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let engine = Arc::new(Engine::new(rt.handle().clone(), Config::default()));
        let dir = tempfile::tempdir().unwrap();
        let mut bridge = Bridge::new(rt.handle().clone(), engine.clone(), mode, dir.path().to_path_buf(), || {});
        let port = bridge.start(0).unwrap();
        Fixture { rt, engine, bridge, base: format!("http://127.0.0.1:{port}"), dir }
    }

    fn post(f: &Fixture, body: serde_json::Value, origin: Option<&str>) -> (u16, serde_json::Value) {
        f.rt.block_on(async {
            let mut req = reqwest::Client::new()
                .post(format!("{}/tasks", f.base))
                .header("content-type", "application/json")
                .body(body.to_string());
            if let Some(o) = origin {
                req = req.header("origin", o);
            }
            let resp = req.send().await.unwrap();
            let status = resp.status().as_u16();
            (status, serde_json::from_slice(&resp.bytes().await.unwrap()).unwrap_or_default())
        })
    }

    #[test]
    fn ping_records_heartbeat() {
        let f = fixture(BridgeMode::Silent);
        assert!(f.bridge.last_ping().is_none());
        let bytes =
            f.rt.block_on(async { reqwest::get(format!("{}/ping", f.base)).await.unwrap().bytes().await.unwrap() });
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["app"], "swoop");
        assert_eq!(body["media_handoff"], true);
        assert!(f.bridge.last_ping().is_some());
    }

    #[test]
    fn silent_mode_adds_task_with_cookie() {
        static BODY: &[u8] = b"%PDF-1.7 hello swoop";
        let url = file_server(BODY);
        let f = fixture(BridgeMode::Silent);

        // 没带 Cookie：探测 403 → 422，浏览器应回退
        let (status, body) = post(&f, json!({ "url": url }), Some("chrome-extension://abc"));
        assert_eq!(status, 422, "{body}");
        assert!(body["error"].as_str().unwrap().contains("403"));
        assert!(f.engine.snapshot().is_empty());

        let (status, body) = post(
            &f,
            json!({ "url": url, "referrer": "https://example.com/", "headers": [["Cookie", "token=1"]] }),
            Some("chrome-extension://abc"),
        );
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["file_name"], "report.pdf");
        assert_eq!(body["size"], BODY.len());
        assert!(matches!(f.bridge.try_recv(), Some(BridgeEvent::Added { file_name, .. }) if file_name == "report.pdf"));

        let id = swoop_core::TaskId(body["id"].as_u64().unwrap());
        let t0 = Instant::now();
        while f.engine.snapshot_one(id).unwrap().status != TaskStatus::Completed {
            assert!(t0.elapsed() < Duration::from_secs(10), "{:?}", f.engine.snapshot_one(id).unwrap().status);
            std::thread::sleep(Duration::from_millis(30));
        }
        assert_eq!(std::fs::read(f.dir.path().join("report.pdf")).unwrap(), BODY);
    }

    #[test]
    fn ask_mode_hands_probe_to_ui() {
        static BODY: &[u8] = b"0123456789";
        let url = file_server(BODY);
        let f = fixture(BridgeMode::Ask);
        let (status, body) = post(&f, json!({ "url": url, "headers": [["Cookie", "token=1"]] }), None);
        assert_eq!(status, 200, "{body}");
        assert!(body["id"].is_null());
        let token = match f.bridge.try_recv() {
            Some(BridgeEvent::AskPending { token, url: u, headers }) => {
                assert_eq!(u, url);
                assert_eq!(headers, vec![("Cookie".to_string(), "token=1".to_string())]);
                token
            }
            _ => panic!("探测前应先收到 AskPending 事件"),
        };
        match f.bridge.try_recv() {
            Some(BridgeEvent::Ask { token: t, file_name, size }) => {
                assert_eq!(t, token);
                assert_eq!(file_name, "report.pdf");
                assert_eq!(size, Some(10));
            }
            _ => panic!("应收到 Ask 事件"),
        }
        assert!(f.engine.snapshot().is_empty(), "询问模式不应直接建任务");
    }

    #[test]
    fn ask_mode_withdraws_dialog_when_probe_rejects_download() {
        static BODY: &[u8] = b"0123456789";
        let url = file_server(BODY);
        let f = fixture(BridgeMode::Ask);
        // 浏览器那边是 11 字节，探测到 10 字节：不是同一份文件，交回浏览器
        let (status, body) = post(
            &f,
            json!({ "url": url, "size": 11, "mime": "application/pdf", "headers": [["Cookie", "token=1"]] }),
            None,
        );
        assert_eq!(status, 422, "{body}");
        let Some(BridgeEvent::AskPending { token, .. }) = f.bridge.try_recv() else {
            panic!("探测前应先收到 AskPending 事件");
        };
        match f.bridge.try_recv() {
            Some(BridgeEvent::AskWithdrawn { token: t, reason }) => {
                assert_eq!(t, token);
                assert!(reason.contains("11"), "{reason}");
            }
            _ => panic!("应收到 AskWithdrawn 事件"),
        }
        assert!(f.bridge.try_recv().is_none());
    }

    #[test]
    fn dropped_ask_request_withdraws_pending_dialog() {
        let (tx, rx) = mpsc::channel();
        let shared = Shared {
            engine: Arc::new(Engine::new(tokio::runtime::Runtime::new().unwrap().handle().clone(), Config::default())),
            mode: Mutex::new(BridgeMode::Ask),
            dir: Mutex::new(PathBuf::new()),
            categories: Mutex::new(crate::categories::Categories::default()),
            last_ping: Mutex::new(None),
            next_token: AtomicU64::new(7),
            events: tx,
            wake: Box::new(|| {}),
        };
        drop(PendingAsk::begin(&shared, "https://example.test/a.zip", &[]));
        assert!(matches!(rx.try_recv(), Ok(BridgeEvent::AskPending { token: 7, .. })));
        assert!(matches!(rx.try_recv(), Ok(BridgeEvent::AskWithdrawn { token: 7, .. })));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn ftp_manual_handoff_probes_local_server_without_http_context() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ftp://{}/archive.zip", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            let start = Instant::now();
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(start.elapsed() < Duration::from_secs(5), "未收到 FTP 探测");
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("{error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            stream.write_all(b"220 Local FTP fixture\r\n").unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut commands = Vec::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                let command = line.split_whitespace().next().unwrap().to_string();
                let reply = match command.as_str() {
                    "USER" => "331 Password required\r\n",
                    "PASS" => "230 Anonymous login accepted\r\n",
                    "PWD" => "257 \"/\"\r\n",
                    "TYPE" => "200 Binary type\r\n",
                    "SIZE" => "213 42\r\n",
                    "MDTM" => "213 20261011000000\r\n",
                    "REST" => "350 Restart accepted\r\n",
                    "QUIT" => "221 Goodbye\r\n",
                    _ => panic!("非探测 FTP 命令：{command}"),
                };
                commands.push(command.clone());
                stream.write_all(reply.as_bytes()).unwrap();
                if command == "QUIT" {
                    break;
                }
            }
            commands
        });
        let f = fixture(BridgeMode::Ask);
        f.engine
            .set_network_policy(swoop_core::NetworkPolicy { use_system_proxy: false, retries: 0, ..Default::default() })
            .unwrap();
        let (status, body) = post(&f, json!({ "url": url, "headers": [] }), Some("chrome-extension://abc"));
        let commands = server.join().unwrap();
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["file_name"], "archive.zip");
        assert_eq!(body["size"], 42);
        assert!(commands.iter().any(|command| command == "SIZE"));
        assert!(!commands.iter().any(|command| command == "RETR"));
        match f.bridge.try_recv() {
            Some(BridgeEvent::AskPending { url: received, headers, .. }) => {
                assert_eq!(received, url);
                assert!(headers.is_empty());
            }
            _ => panic!("应先收到 FTP AskPending 事件"),
        }
        match f.bridge.try_recv() {
            Some(BridgeEvent::Ask { file_name, size, .. }) => {
                assert_eq!(file_name, "archive.zip");
                assert_eq!(size, Some(42));
            }
            _ => panic!("应收到 FTP Ask 事件"),
        }
        assert!(f.engine.snapshot().is_empty());
    }

    #[test]
    fn ftp_http_context_credentials_and_media_are_rejected_before_network() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let host = listener.local_addr().unwrap();
        let f = fixture(BridgeMode::Ask);
        for scheme in ["ftp", "ftps"] {
            let url = format!("{scheme}://{host}/archive.zip");
            for body in [
                json!({ "url": url, "headers": [["User-Agent", "Browser/1"]] }),
                json!({ "url": url, "headers": [["Cookie", "session=private"]] }),
                json!({ "url": url, "referrer": "https://example.test/page" }),
                json!({ "url": url, "media": "hls" }),
                json!({ "url": format!("{scheme}://user:secret@{host}/archive.zip"), "headers": [] }),
            ] {
                let (status, response) = post(&f, body, Some("moz-extension://abc"));
                assert_eq!(status, 422, "{response}");
            }
        }
        assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        assert!(f.bridge.try_recv().is_none());
        assert!(f.engine.snapshot().is_empty());
    }

    #[test]
    fn media_handoff_never_adds_manifest_to_http_engine() {
        for mode in [BridgeMode::Silent, BridgeMode::Ask] {
            let f = fixture(mode);
            let (status, body) = post(
                &f,
                json!({"url":"https://media.example.test/master.m3u8", "media":"hls", "headers":[["User-Agent", "SwoopTest"]]}),
                Some("chrome-extension://abc"),
            );
            assert_eq!(status, 200, "{body}");
            assert!(body["id"].is_null());
            assert_eq!(body["file_name"], "master.mp4");
            assert!(matches!(f.bridge.try_recv(), Some(BridgeEvent::Media { .. })));
            assert!(f.engine.snapshot().is_empty());
            let (status, _) = post(
                &f,
                json!({"url":"https://media.example.test/m.mpd", "media":"dash", "headers":[["Cookie", "session=private"]]}),
                None,
            );
            assert_eq!(status, 422);
            assert!(f.bridge.try_recv().is_none());
            let (status, _) = post(&f, json!({"url":"https://media.example.test/m", "media":"unknown"}), None);
            assert_eq!(status, 400);
            assert!(f.engine.snapshot().is_empty());
        }
    }

    #[test]
    fn browser_silent_download_obeys_category_directory() {
        let url = file_server(b"category file");
        let f = fixture(BridgeMode::Silent);
        let categories = crate::categories::Categories { enabled: true, ..Default::default() };
        f.bridge.set_categories(categories);
        let (status, body) = post(&f, json!({ "url": url, "headers": [["Cookie", "token=1"]] }), None);
        assert_eq!(status, 200, "{body}");
        let id = swoop_core::TaskId(body["id"].as_u64().unwrap());
        let until = Instant::now();
        while f.engine.snapshot_one(id).unwrap().status != TaskStatus::Completed {
            assert!(until.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(20));
        }
        let task = f.engine.snapshot_one(id).unwrap();
        assert_eq!(task.path.parent().unwrap(), f.dir.path().join("Documents"));
    }

    #[test]
    fn rpc_handoff_uses_requested_name_categories_and_explicit_directory() {
        use crate::aria2_rpc::protocol::{AddUri, Backend};
        let f = fixture(BridgeMode::Silent);
        f.bridge.set_categories(crate::categories::Categories { enabled: true, ..Default::default() });
        let url = file_server(b"rpc download");
        let backend = f.bridge.rpc_backend();
        for explicit in [false, true] {
            let custom = f.dir.path().join("chosen");
            let id =
                f.rt.block_on(backend.add_uri(AddUri {
                    url: url.clone(),
                    out: Some("manual.zip".into()),
                    dir: explicit.then(|| custom.clone()),
                    headers: vec![("Cookie".into(), "token=1".into())],
                }))
                .unwrap();
            let expected = if explicit { custom } else { f.dir.path().join("Archives") }.join("manual.zip");
            let started = Instant::now();
            while backend.snapshot(id).unwrap().task.status != TaskStatus::Completed {
                assert!(started.elapsed() < Duration::from_secs(5));
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(std::fs::read(expected).unwrap(), b"rpc download");
        }
    }

    #[test]
    fn rpc_waits_for_confirmation_and_cancellation_creates_no_task() {
        use crate::aria2_rpc::protocol::{AddUri, Backend};
        let f = fixture(BridgeMode::Ask);
        let backend = f.bridge.rpc_backend();
        let request = AddUri {
            url: file_server(b"rpc ask"),
            out: Some("review.pdf".into()),
            dir: None,
            headers: vec![("Cookie".into(), "token=1".into())],
        };
        let response = f.rt.spawn(async move { backend.add_uri(request).await });
        let event = f.bridge.events.recv_timeout(Duration::from_secs(5)).unwrap();
        let BridgeEvent::RpcAsk(ask) = event else { panic!("expected RPC confirmation") };
        assert_eq!(ask.options.file_name.as_deref(), Some("review.pdf"));
        assert_eq!(ask.options.dir, f.dir.path());
        assert!(f.engine.snapshot().is_empty());
        assert!(!response.is_finished());
        drop(ask);
        assert!(f.rt.block_on(response).unwrap().is_err());
        assert!(f.engine.snapshot().is_empty());
    }

    #[test]
    fn rpc_controls_desktop_task_and_keeps_removed_status_for_polling() {
        use crate::aria2_rpc::protocol::{Action, Backend};
        let f = fixture(BridgeMode::Silent);
        f.engine.stop_queue(swoop_core::MAIN_QUEUE_ID).unwrap();
        let backend = f.bridge.rpc_backend();
        let id = f
            .engine
            .add(AddOptions { url: "https://example.test/item".into(), dir: f.dir.path().into(), ..Default::default() })
            .unwrap();
        backend.control(id, Action::Pause).unwrap();
        assert_eq!(f.engine.snapshot_one(id).unwrap().status, TaskStatus::Paused);
        backend.control(id, Action::Unpause).unwrap();
        assert_eq!(f.engine.snapshot_one(id).unwrap().status, TaskStatus::Queued);
        backend.control(id, Action::Remove).unwrap();
        assert!(f.engine.snapshot_one(id).is_none());
        assert!(backend.snapshot(id).unwrap().removed);
        assert_eq!(backend.snapshots().len(), 1);
        assert!(backend.control(id, Action::Unpause).is_err());
    }

    #[test]
    fn rejects_web_origin_and_bad_requests() {
        let f = fixture(BridgeMode::Silent);
        let (status, _) = post(&f, json!({ "url": "http://127.0.0.1:1/x" }), Some("https://evil.com"));
        assert_eq!(status, 403);
        let (status, _) = post(&f, json!({ "nope": 1 }), None);
        assert_eq!(status, 400);
        let (status, _) = post(&f, json!({ "url": "file:///tmp/a" }), None);
        assert_eq!(status, 422);

        let status = f.rt.block_on(async {
            let client = reqwest::Client::new();
            let text_plain = client
                .post(format!("{}/tasks", f.base))
                .header("content-type", "text/plain")
                .body(r#"{"url":"http://a/b"}"#)
                .send()
                .await
                .unwrap()
                .status();
            assert_eq!(text_plain, 415);
            let huge = client
                .post(format!("{}/tasks", f.base))
                .header("content-type", "application/json")
                .body(vec![b' '; MAX_BODY + 1])
                .send()
                .await
                .unwrap()
                .status();
            assert_eq!(huge, 413);
            client.get(format!("{}/nope", f.base)).send().await.unwrap().status()
        });
        assert_eq!(status, 404);
    }

    #[test]
    fn port_in_use_and_restart() {
        let f = fixture(BridgeMode::Silent);
        let port = f.bridge.port().unwrap();
        let mut other = Bridge::new(f.rt.handle().clone(), f.engine.clone(), BridgeMode::Silent, PathBuf::new(), || {});
        let err = other.start(port).unwrap_err();
        assert!(err.contains("占用"), "{err}");
        assert!(other.port().is_none());

        // 停掉后端口释放，可以重新绑定
        let mut f = f;
        f.bridge.stop();
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(other.start(port).unwrap(), port);
    }
}
