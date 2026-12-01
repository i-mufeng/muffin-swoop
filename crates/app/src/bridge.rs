//! 浏览器桥接：只绑 127.0.0.1 的本地 HTTP 服务，接收浏览器扩展交来的下载。
//!
//! 协议与安全边界见 `docs/browser-extension.md`。Swoop 接收新任务或更新原任务后返回 200，
//! 浏览器收到有效响应再取消自己的下载。

use std::collections::HashMap;
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, HOST, HeaderValue, ORIGIN, WWW_AUTHENTICATE};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;
use swoop_core::{AddOptions, BrowserDownload, Engine, LinkRefreshTarget, MAIN_QUEUE_ID, Store, TaskId};
use tokio::runtime::Handle;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

pub const DEFAULT_PORT: u16 = 51230;
const PAIRING_KEY: &str = "bridge_pairing_token";
const MAX_BODY: usize = 64 * 1024;
/// 接管前的探测上限；扩展那边在等，超时就让浏览器自己下
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// Chromium 会在约 15 秒后释放文件名回调，留出识别下载和返回响应的时间。
const REFRESH_TIMEOUT: Duration = Duration::from_secs(10);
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
    /// 静默模式：任务已加入引擎
    Added {
        id: swoop_core::TaskId,
        file_name: String,
    },
    /// 询问模式：开始探测前先让 UI 弹出新建对话框，文件信息稍后由 `Ask` / `AskWithdrawn` 补上
    AskPending {
        token: u64,
        url: String,
        headers: Vec<(String, String)>,
        source_page: Option<String>,
        filename: Option<String>,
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
    RefreshProposed {
        id: TaskId,
        token: u64,
        url: String,
        filename: String,
        size: u64,
        deadline: Instant,
    },
    RefreshFinished {
        id: TaskId,
        token: u64,
        /// None 表示已取消或连接已关闭。
        result: Option<Result<(), String>>,
    },
}

/// UI 线程与服务共享的状态
struct Shared {
    engine: Arc<Engine>,
    mode: Mutex<BridgeMode>,
    dir: Mutex<PathBuf>,
    categories: Mutex<crate::categories::Categories>,
    pairing: Mutex<Pairing>,
    refresh: Mutex<HashMap<TaskId, RefreshEntry>>,
    /// 连接桌面事件与异步请求的编号
    next_token: AtomicU64,
    events: mpsc::Sender<BridgeEvent>,
    /// 有新事件时唤醒 UI（egui 空闲时不会自己重绘）
    wake: Box<dyn Fn() + Send + Sync>,
}

#[derive(Default)]
struct Pairing {
    token: Option<String>,
    last_ping: Option<SystemTime>,
}

impl Pairing {
    fn accepts(&self, authorization: Option<&str>) -> bool {
        let Some(expected) = self.token.as_deref() else { return false };
        let Some(actual) = authorization.and_then(|v| v.strip_prefix("Bearer ")) else { return false };
        actual.len() == expected.len() && actual.bytes().zip(expected.bytes()).fold(0u8, |d, (a, b)| d | (a ^ b)) == 0
    }

    fn reset(&mut self, store: &Store) -> anyhow::Result<()> {
        let token = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
        store.set_setting(PAIRING_KEY, &token)?;
        *self = Self { token: Some(token), last_ping: None };
        Ok(())
    }
}

impl Shared {
    fn emit(&self, ev: BridgeEvent) {
        let _ = self.events.send(ev);
        (self.wake)();
    }

    fn refresh_entries(&self) -> MutexGuard<'_, HashMap<TaskId, RefreshEntry>> {
        let mut entries = self.refresh.lock().unwrap();
        entries.retain(|id, entry| self.engine.link_refresh_target(*id).as_ref() == Some(&entry.target));
        entries
    }
}

#[derive(Serialize)]
struct RefreshCandidate {
    id: TaskId,
    filename: String,
    size: u64,
    referrer: String,
}

struct RefreshEntry {
    target: LinkRefreshTarget,
    candidate: RefreshCandidate,
    approval: Option<RefreshApproval>,
}

struct RefreshApproval {
    token: u64,
    decision: Option<oneshot::Sender<bool>>,
}

/// 连接中止时撤回本次确认。编号确保旧请求的清理不会撤回后续发出的请求。
struct PendingRefresh<'a> {
    shared: &'a Shared,
    id: TaskId,
    token: u64,
    result: Option<Result<(), String>>,
}

impl Drop for PendingRefresh<'_> {
    fn drop(&mut self) {
        {
            let mut entries = self.shared.refresh.lock().unwrap();
            if entries
                .get(&self.id)
                .and_then(|entry| entry.approval.as_ref())
                .is_some_and(|approval| approval.token == self.token)
            {
                entries.remove(&self.id);
            }
        }
        self.shared.emit(BridgeEvent::RefreshFinished {
            id: self.id,
            token: self.token,
            result: self.result.take(),
        });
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
    fn begin(
        shared: &'a Shared,
        url: &str,
        headers: &[(String, String)],
        source_page: Option<String>,
        filename: Option<String>,
    ) -> Self {
        let token = shared.next_token.fetch_add(1, Ordering::Relaxed);
        shared.emit(BridgeEvent::AskPending {
            token,
            url: url.to_string(),
            headers: headers.to_vec(),
            source_page,
            filename,
        });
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
            pairing: Mutex::default(),
            refresh: Mutex::default(),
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
            self.shared.refresh.lock().unwrap().clear();
            tracing::info!(port = r.port, "浏览器桥接已停止");
        }
    }

    pub fn port(&self) -> Option<u16> {
        self.running.as_ref().map(|r| r.port)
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

    pub fn load_pairing_token(&self, store: &Store) -> anyhow::Result<()> {
        let mut pairing = self.shared.pairing.lock().unwrap();
        let token = store.get_setting(PAIRING_KEY)?;
        if let Some(token) = token.filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())) {
            if pairing.token.as_ref() != Some(&token) {
                self.shared.refresh.lock().unwrap().clear();
            }
            *pairing = Pairing { token: Some(token), last_ping: None };
        } else {
            pairing.reset(store)?;
            self.shared.refresh.lock().unwrap().clear();
        }
        Ok(())
    }

    pub fn pairing_token(&self) -> Option<String> {
        self.shared.pairing.lock().unwrap().token.clone()
    }

    pub fn reset_pairing_token(&self, store: &Store) -> anyhow::Result<()> {
        let mut pairing = self.shared.pairing.lock().unwrap();
        pairing.reset(store)?;
        self.shared.refresh.lock().unwrap().clear();
        Ok(())
    }

    pub fn arm_refresh(&self, id: TaskId) -> Result<String, String> {
        if self.running.is_none() {
            return Err(swoop_i18n::tr!("当前任务无法从浏览器刷新地址").into());
        }
        let mut entries = self.shared.refresh_entries();
        if let Some(entry) = entries.get(&id) {
            return Ok(entry.candidate.referrer.clone());
        }
        let target = self.shared.engine.link_refresh_target(id)
            .ok_or_else(|| swoop_i18n::tr!("当前任务无法从浏览器刷新地址").to_string())?;
        let referrer = target.referrer.as_deref().and_then(normalize_http_url);
        let size = target.size.filter(|&size| size > 0);
        let (false, Some(referrer), Some(size)) = (target.file_name.is_empty(), referrer, size) else {
            return Err(swoop_i18n::tr!("缺少来源页或文件大小，请在下载属性中手动更新地址").into());
        };
        let candidate = RefreshCandidate {
            id,
            filename: target.file_name.clone(),
            size,
            referrer: referrer.clone(),
        };
        entries.insert(id, RefreshEntry { target, candidate, approval: None });
        Ok(referrer)
    }

    pub fn refresh_armed(&self, id: TaskId) -> bool {
        self.shared.refresh_entries().contains_key(&id)
    }

    pub fn cancel_refresh(&self, id: TaskId) {
        self.shared.refresh.lock().unwrap().remove(&id);
    }

    pub fn respond_refresh(&self, id: TaskId, token: u64, accepted: bool) -> bool {
        let mut entries = self.shared.refresh_entries();
        let Some(approval) = entries.get_mut(&id).and_then(|entry| entry.approval.as_mut()) else {
            return false;
        };
        approval.token == token && approval.decision.take().is_some_and(|decision| decision.send(accepted).is_ok())
    }

    /// 最近一次配对成功的扩展心跳
    pub fn last_ping(&self) -> Option<SystemTime> {
        self.shared.pairing.lock().unwrap().last_ping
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
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let request_cancel = cancel.clone();
            let svc = service_fn(move |req: Request<Incoming>| {
                let request = handle(shared.clone(), request_cancel.clone(), port, req);
                async move {
                    match tokio::time::timeout(REQUEST_TIMEOUT, request).await {
                        Ok(response) => response,
                        Err(_) => Ok(error(StatusCode::REQUEST_TIMEOUT, swoop_i18n::tr!("请求超时"))),
                    }
                }
            });
            let conn = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(REQUEST_TIMEOUT)
                .serve_connection(TokioIo::new(stream), svc);
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {}
                _ = conn => {}
            }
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

async fn handle(
    shared: Arc<Shared>,
    cancel: CancellationToken,
    port: u16,
    req: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let header = |name| req.headers().get(name).map(|v: &HeaderValue| v.to_str().unwrap_or(""));
    if let Err(reason) = authorize(header(HOST), header(ORIGIN), port) {
        tracing::warn!(host = ?header(HOST), origin = ?header(ORIGIN), "拒绝桥接请求: {reason}");
        return Ok(error(StatusCode::FORBIDDEN, reason));
    }
    let resp = match (req.method(), req.uri().path()) {
        (&Method::GET, "/ping") => {
            let mut pairing = shared.pairing.lock().unwrap();
            let paired = pairing.accepts(header(AUTHORIZATION));
            if paired {
                pairing.last_ping = Some(SystemTime::now());
            }
            let refresh_pending = paired && !shared.refresh_entries().is_empty();
            reply(
                StatusCode::OK,
                json!({
                    "app": "swoop",
                    "version": env!("CARGO_PKG_VERSION"),
                    "media_handoff": true,
                    "protocol": 2,
                    "paired": paired,
                    "refresh_pending": refresh_pending,
                }),
            )
        }
        (&Method::POST, "/tasks") => {
            if shared.pairing.lock().unwrap().accepts(header(AUTHORIZATION)) {
                post_task(&shared, req).await
            } else {
                pairing_required()
            }
        }
        (&Method::GET, "/refresh") => {
            let pairing = shared.pairing.lock().unwrap();
            if pairing.accepts(header(AUTHORIZATION)) {
                let entries = shared.refresh_entries();
                let candidates: Vec<_> = entries.values().map(|entry| &entry.candidate).collect();
                reply(StatusCode::OK, json!({ "candidates": candidates }))
            } else {
                pairing_required()
            }
        }
        (&Method::POST, "/refresh") => post_refresh(&shared, &cancel, req).await,
        (_, "/ping" | "/tasks" | "/refresh") => error(StatusCode::METHOD_NOT_ALLOWED, swoop_i18n::tr!("不支持的方法")),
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
    source_page: Option<String>,
    #[serde(default)]
    filename: Option<String>,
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
}

#[derive(Deserialize)]
struct RefreshRequest {
    id: TaskId,
    url: String,
    filename: String,
    size: u64,
    source_page: String,
    #[serde(default)]
    referrer: Option<String>,
    #[serde(default)]
    headers: Vec<(String, String)>,
    #[serde(default)]
    redirect_cookies: Vec<(String, String)>,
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

fn normalize_http_url(url: &str) -> Option<String> {
    let mut url = url::Url::parse(url).ok()?;
    if !matches!(url.scheme(), "http" | "https") || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    url.set_fragment(None);
    Some(url.into())
}

async fn read_json<T: DeserializeOwned>(req: Request<Incoming>) -> Result<T, (StatusCode, String)> {
    // 要求 JSON：网页的"简单请求"（text/plain 表单）无法带这个类型，多一道防线
    let is_json = req
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    if !is_json {
        return Err((StatusCode::UNSUPPORTED_MEDIA_TYPE, swoop_i18n::tr!("需要 application/json").into()));
    }
    let body = Limited::new(req.into_body(), MAX_BODY)
        .collect()
        .await
        .map_err(|_| (StatusCode::PAYLOAD_TOO_LARGE, swoop_i18n::tr!("请求体过大或读取失败").into()))?;
    serde_json::from_slice(&body.to_bytes())
        .map_err(|e| (StatusCode::BAD_REQUEST, swoop_i18n::trf!("请求体无效：{e}")))
}

fn add_referrer(headers: &mut Vec<(String, String)>, referrer: Option<String>) {
    if let Some(value) = referrer.filter(|r| !r.is_empty())
        && !headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("referer"))
    {
        headers.push(("Referer".into(), value));
    }
}

async fn post_refresh(shared: &Shared, cancel: &CancellationToken, req: Request<Incoming>) -> Response<Full<Bytes>> {
    let authorization = req.headers().get(AUTHORIZATION).and_then(|value| value.to_str().ok()).map(str::to_owned);
    if !shared.pairing.lock().unwrap().accepts(authorization.as_deref()) {
        return pairing_required();
    }
    let task: RefreshRequest = match read_json(req).await {
        Ok(task) => task,
        Err((status, reason)) => return error(status, &reason),
    };
    let Some(url) = normalize_http_url(&task.url) else {
        return error(StatusCode::UNPROCESSABLE_ENTITY, swoop_i18n::tr!("仅支持不含用户名密码的 HTTP(S) 链接"));
    };
    let source_page = normalize_http_url(&task.source_page);
    let mut headers = task.headers;
    add_referrer(&mut headers, task.referrer);
    headers.extend(redirect_cookie_headers(&url, &task.redirect_cookies));
    if let Err(reason) = swoop_core::probe::build_headers(&headers) {
        return error(StatusCode::UNPROCESSABLE_ENTITY, &reason.to_string());
    }

    let stale = || error(StatusCode::CONFLICT, swoop_i18n::tr!("刷新地址请求已失效"));
    let (mut pending, decision) = {
        let pairing = shared.pairing.lock().unwrap();
        if !pairing.accepts(authorization.as_deref()) {
            return pairing_required();
        }
        let mut entries = shared.refresh_entries();
        if !entries.contains_key(&task.id) || cancel.is_cancelled() {
            return stale();
        }
        let mismatch = || error(StatusCode::UNPROCESSABLE_ENTITY, swoop_i18n::tr!("下载信息与待刷新任务不匹配"));
        let mut matching = entries.values_mut().filter(|entry| {
            entry.candidate.filename == task.filename
                && entry.candidate.size == task.size
                && source_page.as_deref() == Some(entry.candidate.referrer.as_str())
        });
        let Some(entry) = matching.next() else { return mismatch() };
        if matching.next().is_some() {
            return error(
                StatusCode::CONFLICT,
                swoop_i18n::tr!("有多个待刷新的任务符合本次下载，请在 Swoop 中只保留一个待刷新任务"),
            );
        }
        if entry.candidate.id != task.id {
            return mismatch();
        }
        if entry.approval.is_some() {
            return stale();
        }
        let token = shared.next_token.fetch_add(1, Ordering::Relaxed);
        let (sender, decision) = oneshot::channel();
        entry.approval = Some(RefreshApproval { token, decision: Some(sender) });
        (PendingRefresh { shared, id: task.id, token, result: None }, decision)
    };
    let deadline = Instant::now() + REFRESH_TIMEOUT;
    shared.emit(BridgeEvent::RefreshProposed {
        id: task.id,
        token: pending.token,
        url: url.clone(),
        filename: task.filename,
        size: task.size,
        deadline,
    });

    match tokio::select! {
        biased;
        _ = tokio::time::sleep_until(deadline.into()) => None,
        answer = decision => Some(answer),
    } {
        Some(Ok(true)) => {}
        Some(Ok(false)) => return error(StatusCode::CONFLICT, swoop_i18n::tr!("动作已取消")),
        Some(Err(_)) => return stale(),
        None => {
            let reason = swoop_i18n::tr!("等待确认刷新地址超时");
            pending.result = Some(Err(reason.into()));
            return error(StatusCode::REQUEST_TIMEOUT, reason);
        }
    }

    // 在更新前再核对配对与本次确认，防止令牌重置、取消或服务重启后使用旧请求。
    let updated = {
        let pairing = shared.pairing.lock().unwrap();
        let entries = shared.refresh.lock().unwrap();
        let entry = entries.get(&task.id).filter(|entry| {
            entry.approval.as_ref().is_some_and(|approval| approval.token == pending.token)
        });
        let Some(entry) = entry else { return stale() };
        if !pairing.accepts(authorization.as_deref()) || cancel.is_cancelled() {
            return stale();
        }
        shared.engine.refresh_task_url(&entry.target, &url, headers)
    };
    match updated {
        Ok(()) => {
            pending.result = Some(Ok(()));
            reply(StatusCode::OK, json!({ "id": task.id }))
        }
        Err(reason) => {
            let reason = reason.to_string();
            let response = error(StatusCode::UNPROCESSABLE_ENTITY, &reason);
            pending.result = Some(Err(reason));
            response
        }
    }
}

async fn post_task(shared: &Shared, req: Request<Incoming>) -> Response<Full<Bytes>> {
    let task: TaskRequest = match read_json(req).await {
        Ok(task) => task,
        Err((status, reason)) => return error(status, &reason),
    };
    let mut headers = task.headers;
    add_referrer(&mut headers, task.referrer);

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
    let source_page = task.source_page.as_deref().and_then(normalize_http_url);
    let filename = task.filename.filter(|name| {
        !name.is_empty() && !matches!(name.as_str(), "." | "..")
            && !name.contains(['/', '\\']) && !name.chars().any(char::is_control)
    });
    let mode = *shared.mode.lock().unwrap();
    let started = Instant::now();
    let (pending, probed) = {
        let mut probe =
            std::pin::pin!(tokio::time::timeout(PROBE_TIMEOUT, shared.engine.probe_url(&task.url, &headers)));
        // 探测要再请求一次服务器，可能要好几秒；询问模式下没能马上结束就先把对话框弹出来，用户不必干等。
        // 链接或请求头不合法会立刻失败，这种不弹，免得对话框一闪而过
        let early = match mode {
            BridgeMode::Ask => tokio::time::timeout(ASK_GRACE, &mut probe).await.ok(),
            BridgeMode::Silent => None,
        };
        let pending = (mode == BridgeMode::Ask && matches!(early, None | Some(Ok(Ok(_)))))
            .then(|| PendingAsk::begin(shared, &task.url, &headers, source_page.clone(), filename.clone()));
        let probed = match early {
            Some(probed) => probed,
            None => probe.await,
        };
        (pending, probed)
    };
    tracing::info!(elapsed_ms = started.elapsed().as_millis() as u64, "浏览器下载探测结束");
    let checked = match probed {
        Ok(Ok(info)) => match mismatch(task.mime.as_deref(), task.size, &info) {
            None => Ok(info),
            Some(reason) => {
                tracing::info!("不接管: {reason}");
                Err(reason)
            }
        },
        Ok(Err(e)) => Err(swoop_i18n::trf!("探测失败：{e}")),
        Err(_) => Err(swoop_i18n::tr!("探测超时").to_string()),
    };
    let info = match checked {
        Ok(info) => info,
        Err(reason) => {
            if let Some(pending) = pending {
                pending.withdraw(&reason);
            }
            return error(StatusCode::UNPROCESSABLE_ENTITY, &reason);
        }
    };
    let size = info.size.or(task.size.filter(|&size| size > 0));
    tracing::info!(name = %info.file_name, ?size, "收到浏览器下载");

    match mode {
        BridgeMode::Silent => {
            let dir = shared.dir.lock().unwrap().clone();
            let dir = shared.categories.lock().unwrap().target(&dir, &task.url, Some(&info.file_name));
            // 复用刚才的探测，少请求一次：一次性/限次链接经不起反复请求
            let options = AddOptions { url: task.url, dir, file_name: None, headers, sha256: None };
            let source = BrowserDownload { source_page, file_name: filename, size };
            match shared.engine.enqueue_browser_download(options, MAIN_QUEUE_ID, source, Some(info.clone())) {
                Ok(id) => {
                    shared.emit(BridgeEvent::Added { id, file_name: info.file_name.clone() });
                    reply(StatusCode::OK, json!({ "id": id.0, "file_name": info.file_name, "size": size }))
                }
                Err(e) => error(StatusCode::UNPROCESSABLE_ENTITY, &e.to_string()),
            }
        }
        BridgeMode::Ask => {
            let resp = json!({ "id": null, "file_name": info.file_name, "size": size });
            if let Some(pending) = pending {
                pending.resolve(info.file_name, size);
            }
            reply(StatusCode::OK, resp)
        }
    }
}

fn reply(status: StatusCode, body: serde_json::Value) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json; charset=utf-8")
        .header(CACHE_CONTROL, "no-store")
        .body(Full::new(Bytes::from(body.to_string())))
        .expect(swoop_i18n::tr!("静态响应头"))
}

fn pairing_required() -> Response<Full<Bytes>> {
    let mut response = reply(
        StatusCode::UNAUTHORIZED,
        json!({ "code": "pairing_required", "error": swoop_i18n::tr!("请更新浏览器扩展，并在扩展设置中粘贴 Swoop 配对令牌") }),
    );
    response.headers_mut().insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    response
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
        assert_eq!(headers, vec![(swoop_core::network::REDIRECT_COOKIE.into(), "https://edelivery.oracle.com s=1".into())]);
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
        file_server_with_size(body, Some(body.len()))
    }

    fn file_server_with_size(body: &'static [u8], size: Option<usize>) -> String {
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
                        let length = size.map(|size| format!("Content-Length: {size}\r\n")).unwrap_or_default();
                        format!("HTTP/1.1 200 OK\r\n{length}Connection: close\r\n\r\n")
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
        store: Store,
        base: String,
        dir: tempfile::TempDir,
    }

    fn fixture(mode: BridgeMode) -> Fixture {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let engine = Arc::new(Engine::new(rt.handle().clone(), Config::default()));
        let dir = tempfile::tempdir().unwrap();
        let mut bridge = Bridge::new(rt.handle().clone(), engine.clone(), mode, dir.path().to_path_buf(), || {});
        let store = Store::in_memory().unwrap();
        bridge.load_pairing_token(&store).unwrap();
        let port = bridge.start(0).unwrap();
        Fixture { rt, engine, bridge, store, base: format!("http://127.0.0.1:{port}"), dir }
    }

    fn execute(f: &Fixture, request: reqwest::RequestBuilder) -> (u16, serde_json::Value) {
        f.rt.block_on(async {
            let resp = request.send().await.unwrap();
            let status = resp.status().as_u16();
            (status, serde_json::from_slice(&resp.bytes().await.unwrap()).unwrap())
        })
    }

    fn post(f: &Fixture, body: serde_json::Value, origin: Option<&str>) -> (u16, serde_json::Value) {
        let mut req = reqwest::Client::new()
            .post(format!("{}/tasks", f.base))
            .bearer_auth(f.bridge.pairing_token().unwrap())
            .header("content-type", "application/json")
            .body(body.to_string());
        if let Some(o) = origin {
            req = req.header("origin", o);
        }
        execute(f, req)
    }

    #[test]
    fn ping_is_public_but_only_a_paired_extension_records_a_heartbeat() {
        let f = fixture(BridgeMode::Silent);
        let token = f.bridge.pairing_token().unwrap();
        let client = reqwest::Client::new();
        for (auth, paired) in [(None, false), (Some("wrong"), false), (Some(token.as_str()), true)] {
            let mut request = client.get(format!("{}/ping", f.base));
            if let Some(auth) = auth {
                request = request.bearer_auth(auth);
            }
            let (status, body) = execute(&f, request);
            assert_eq!(status, 200);
            assert!(!body.to_string().contains(&token));
            assert_eq!(body["app"], "swoop");
            assert_eq!(body["media_handoff"], true);
            assert_eq!(body["protocol"], 2);
            assert_eq!(body["paired"], paired);
            assert_eq!(f.bridge.last_ping().is_some(), paired);
        }
        f.bridge.reset_pairing_token(&f.store).unwrap();
        assert!(f.bridge.last_ping().is_none());
    }

    #[test]
    fn failed_reset_preserves_the_active_and_persisted_token() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("settings.db");
        let store = Store::open(&db).unwrap();
        let mut pairing = Pairing::default();
        pairing.reset(&store).unwrap();
        let original = pairing.token.clone().unwrap();
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER deny_reset BEFORE UPDATE ON settings BEGIN SELECT RAISE(ABORT,'denied'); END",
            )
            .unwrap();
        assert!(pairing.reset(&store).is_err());
        assert_eq!(store.get_setting(PAIRING_KEY).unwrap().as_deref(), Some(original.as_str()));
        assert!(pairing.accepts(Some(&format!("Bearer {original}"))));
    }

    #[test]
    fn tasks_require_pairing_with_or_without_extension_origin_and_reset_revokes_previous_token() {
        let f = fixture(BridgeMode::Ask);
        let original = f.bridge.pairing_token().unwrap();
        f.bridge.load_pairing_token(&f.store).unwrap();
        assert_eq!(f.bridge.pairing_token().as_deref(), Some(original.as_str()));
        f.bridge.reset_pairing_token(&f.store).unwrap();
        let current = f.bridge.pairing_token().unwrap();
        assert_ne!(current, original);
        f.bridge.load_pairing_token(&f.store).unwrap();
        assert_eq!(f.bridge.pairing_token(), Some(current.clone()));
        let client = reqwest::Client::new();
        let task = json!({ "url": "https://example.test/demo.m3u8", "media": "hls" });
        for origin in [None, Some("chrome-extension://abc"), Some("moz-extension://abc")] {
            for credential in [None, Some("wrong"), Some(original.as_str())] {
                let mut request = client
                    .post(format!("{}/tasks", f.base))
                    .header("content-type", "application/json")
                    .body(task.to_string());
                if let Some(s) = origin {
                    request = request.header("Origin", s);
                }
                if let Some(s) = credential {
                    request = request.bearer_auth(s);
                }
                let (status, body) = execute(&f, request);
                assert_eq!(status, 401);
                assert_eq!(body["code"], "pairing_required");
                assert_eq!(body["error"], swoop_i18n::tr!("请更新浏览器扩展，并在扩展设置中粘贴 Swoop 配对令牌"));
            }
        }
        assert!(f.bridge.try_recv().is_none());
        assert!(f.engine.snapshot().is_empty());
        let (status, _) = post(&f, task, None);
        assert_eq!(status, 200, "新令牌可立即交接媒体");
        assert!(matches!(f.bridge.try_recv(), Some(BridgeEvent::Media { .. })));
    }

    const REFRESH_PAGE: &str = "https://example.test/downloads?id=1";
    const REFRESH_BODY: &[u8] = b"report contents";

    fn failed_browser_task(f: &Fixture) -> (TaskId, String) {
        f.engine
            .set_network_policy(swoop_core::NetworkPolicy { use_system_proxy: false, retries: 0, ..Default::default() })
            .unwrap();
        let url = file_server(REFRESH_BODY);
        let id = f.engine.enqueue_browser_download(
            AddOptions {
                url: url.clone(),
                dir: f.dir.path().to_path_buf(),
                file_name: None,
                headers: vec![("Referer".into(), "https://example.test/".into())],
                sha256: None,
            },
            MAIN_QUEUE_ID,
            BrowserDownload { source_page: Some(REFRESH_PAGE.into()), ..Default::default() },
            Some(swoop_core::ProbeInfo {
                final_url: url.parse().unwrap(),
                file_name: "report.pdf".into(),
                size: Some(REFRESH_BODY.len() as u64),
                resumable: false,
                etag: None,
                last_modified: None,
                content_type: Some("application/pdf".into()),
            }),
        ).unwrap();
        let start = Instant::now();
        while f.engine.link_refresh_target(id).is_none() {
            assert!(start.elapsed() < Duration::from_secs(5), "{:?}", f.engine.snapshot_one(id));
            std::thread::sleep(Duration::from_millis(10));
        }
        (id, url)
    }

    fn refresh_body(id: TaskId, url: &str) -> serde_json::Value {
        json!({
            "id": id.0,
            "url": url,
            "filename": "report.pdf",
            "size": REFRESH_BODY.len(),
            "source_page": REFRESH_PAGE,
            "referrer": "https://example.test/",
            "headers": [["Cookie", "token=1"]],
        })
    }

    fn refresh_request(f: &Fixture, body: &serde_json::Value) -> reqwest::RequestBuilder {
        reqwest::Client::new()
            .post(format!("{}/refresh", f.base))
            .bearer_auth(f.bridge.pairing_token().unwrap())
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string())
    }

    fn next_bridge_event(f: &Fixture) -> BridgeEvent {
        let start = Instant::now();
        loop {
            if let Some(event) = f.bridge.try_recv() {
                return event;
            }
            assert!(start.elapsed() < Duration::from_secs(5), "桥接事件未送达");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn refresh_endpoints_require_pairing_and_do_not_expose_candidates_to_web_pages() {
        let f = fixture(BridgeMode::Silent);
        let client = reqwest::Client::new();
        let (id, _) = failed_browser_task(&f);
        let old = f.bridge.pairing_token().unwrap();
        f.bridge.reset_pairing_token(&f.store).unwrap();
        assert_eq!(f.bridge.arm_refresh(id).unwrap(), REFRESH_PAGE);
        for method in [Method::GET, Method::POST] {
            for authorization in [None, Some("wrong"), Some(old.as_str())] {
                let mut req = client.request(method.clone(), format!("{}/refresh", f.base));
                if let Some(authorization) = authorization {
                    req = req.bearer_auth(authorization);
                }
                let (status, response) = execute(&f, req);
                assert_eq!(status, 401);
                assert_eq!(response["code"], "pairing_required");
            }
        }
        let (status, _) = execute(
            &f,
            client.get(format!("{}/refresh", f.base))
                .bearer_auth(f.bridge.pairing_token().unwrap())
                .header(ORIGIN, "https://evil.example"),
        );
        assert_eq!(status, 403);
        let (_, ping) = execute(&f, client.get(format!("{}/ping", f.base)));
        assert_ne!(ping["refresh_pending"], true);
        let (_, ping) = execute(
            &f,
            client.get(format!("{}/ping", f.base)).bearer_auth(f.bridge.pairing_token().unwrap()),
        );
        assert_eq!(ping["refresh_pending"], true);
        assert!(f.bridge.try_recv().is_none());
    }

    #[test]
    fn refresh_requires_an_armed_task_and_matching_browser_metadata() {
        let f = fixture(BridgeMode::Silent);
        let (id, original) = failed_browser_task(&f);
        let client = reqwest::Client::new();
        let url = "https://example.test/tokenized/report.pdf?token=new";
        let body = refresh_body(id, url);
        let get = || client.get(format!("{}/refresh", f.base)).bearer_auth(f.bridge.pairing_token().unwrap());
        assert_eq!(execute(&f, get()), (200, json!({"candidates": []})));
        assert_eq!(execute(&f, refresh_request(&f, &body)).0, 409);
        assert_eq!(f.bridge.arm_refresh(id).unwrap(), REFRESH_PAGE);
        assert_eq!(
            execute(&f, get()),
            (200, json!({"candidates": [{"id": id.0, "filename": "report.pdf", "size": REFRESH_BODY.len(), "referrer": REFRESH_PAGE}]})),
        );

        for (key, value) in [
            ("filename", json!("another.pdf")),
            ("size", json!(REFRESH_BODY.len() + 1)),
            ("source_page", json!("https://example.test/downloads?id=2")),
            ("url", json!("ftp://example.test/report.pdf")),
            ("url", json!("https://user:password@example.test/report.pdf")),
        ] {
            let mut invalid = body.clone();
            invalid[key] = value;
            if key == "source_page" {
                invalid["referrer"] = json!(REFRESH_PAGE);
            }
            assert_eq!(execute(&f, refresh_request(&f, &invalid)).0, 422, "{key}");
        }
        assert!(f.bridge.try_recv().is_none());
        assert_eq!(f.engine.snapshot_one(id).unwrap().url, original);
        f.bridge.cancel_refresh(id);
        assert_eq!(execute(&f, get()), (200, json!({"candidates": []})));
        assert_eq!(execute(&f, refresh_request(&f, &body)).0, 409);
    }

    #[test]
    fn refresh_rechecks_uniqueness_if_another_candidate_was_armed() {
        let f = fixture(BridgeMode::Silent);
        let (id, _) = failed_browser_task(&f);
        let (another, _) = failed_browser_task(&f);
        f.bridge.arm_refresh(id).unwrap();
        let candidates = reqwest::Client::new()
            .get(format!("{}/refresh", f.base))
            .bearer_auth(f.bridge.pairing_token().unwrap());
        let (status, response) = execute(&f, candidates);
        assert_eq!(status, 200);
        assert_eq!(response["candidates"].as_array().unwrap().len(), 1);

        f.bridge.arm_refresh(another).unwrap();
        let body = refresh_body(id, "https://example.test/new/report.pdf");
        let (status, response) = execute(&f, refresh_request(&f, &body));
        assert_eq!(status, 409);
        assert_eq!(response["error"], swoop_i18n::tr!("有多个待刷新的任务符合本次下载，请在 Swoop 中只保留一个待刷新任务"));
        assert!(f.bridge.try_recv().is_none());
    }

    #[test]
    fn refresh_only_updates_the_existing_task_after_confirmation_and_cannot_be_replayed() {
        let f = fixture(BridgeMode::Silent);
        let (id, original) = failed_browser_task(&f);
        let replacement = file_server(REFRESH_BODY);
        let body = refresh_body(id, &replacement);
        f.bridge.arm_refresh(id).unwrap();
        let request = refresh_request(&f, &body);
        let approval = f.rt.spawn(async move { request.send().await.unwrap() });
        let token = match next_bridge_event(&f) {
            BridgeEvent::RefreshProposed { id: proposed_id, token, url, filename, size, deadline } => {
                assert_eq!(proposed_id, id);
                assert_eq!(url, replacement);
                assert_eq!(filename, "report.pdf");
                assert_eq!(size, REFRESH_BODY.len() as u64);
                assert!(deadline > Instant::now());
                token
            }
            _ => panic!("应请求用户确认地址"),
        };
        assert_eq!(f.engine.snapshot_one(id).unwrap().url, original);
        assert_eq!(execute(&f, refresh_request(&f, &body)).0, 409);
        assert!(!f.bridge.respond_refresh(id, token + 1, true));
        assert!(f.bridge.respond_refresh(id, token, true));
        assert!(!f.bridge.respond_refresh(id, token, true));

        let (status, response) = f.rt.block_on(async {
            let response = approval.await.unwrap();
            let status = response.status().as_u16();
            (status, serde_json::from_slice::<serde_json::Value>(&response.bytes().await.unwrap()).unwrap())
        });
        assert_eq!((status, response), (200, json!({"id": id.0})));
        assert!(matches!(next_bridge_event(&f), BridgeEvent::RefreshFinished { id: finished, token: t, result: Some(Ok(())) } if finished == id && t == token));
        assert_eq!(f.engine.snapshot_one(id).unwrap().url, replacement);
        assert_eq!(f.engine.snapshot().len(), 1);
        assert_eq!(execute(&f, refresh_request(&f, &body)).0, 409);
        assert!(!f.bridge.refresh_armed(id));
        let start = Instant::now();
        while f.engine.snapshot_one(id).unwrap().status != TaskStatus::Completed {
            assert!(start.elapsed() < Duration::from_secs(5), "{:?}", f.engine.snapshot_one(id));
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(std::fs::read(f.dir.path().join("report.pdf")).unwrap(), REFRESH_BODY);
    }

    #[test]
    fn refresh_rejection_returns_the_download_to_the_browser() {
        let f = fixture(BridgeMode::Ask);
        let (id, original) = failed_browser_task(&f);
        let body = refresh_body(id, "https://example.test/new/report.pdf");
        f.bridge.arm_refresh(id).unwrap();
        let request = refresh_request(&f, &body);
        let approval = f.rt.spawn(async move { request.send().await.unwrap() });
        let BridgeEvent::RefreshProposed { token, .. } = next_bridge_event(&f) else {
            panic!("应请求用户确认地址");
        };
        assert!(f.bridge.respond_refresh(id, token, false));
        assert_eq!(f.rt.block_on(approval).unwrap().status(), StatusCode::CONFLICT);
        assert!(matches!(next_bridge_event(&f), BridgeEvent::RefreshFinished { token: t, result: None, .. } if t == token));
        assert_eq!(f.engine.snapshot_one(id).unwrap().url, original);
        assert!(!f.bridge.refresh_armed(id));
    }

    #[test]
    fn refresh_disconnect_and_token_reset_withdraw_pending_confirmation() {
        let f = fixture(BridgeMode::Silent);
        let (id, original) = failed_browser_task(&f);
        let body = refresh_body(id, "https://example.test/new/report.pdf").to_string();
        let mut stream = std::net::TcpStream::connect(f.base.trim_start_matches("http://")).unwrap();
        let send = |stream: &mut std::net::TcpStream| {
            write!(
                stream,
                "POST /refresh HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                f.base.trim_start_matches("http://"),
                f.bridge.pairing_token().unwrap(),
                body.len(),
                body,
            ).unwrap();
        };
        for reason in ["disconnect", "reset"] {
            f.bridge.arm_refresh(id).unwrap();
            send(&mut stream);
            let BridgeEvent::RefreshProposed { token, .. } = next_bridge_event(&f) else {
                panic!("应请求用户确认地址");
            };
            match reason {
                "disconnect" => stream.shutdown(std::net::Shutdown::Both).unwrap(),
                "reset" => f.bridge.reset_pairing_token(&f.store).unwrap(),
                _ => unreachable!(),
            }
            assert!(matches!(next_bridge_event(&f), BridgeEvent::RefreshFinished { id: finished, token: t, result: None } if finished == id && t == token));
            assert!(!f.bridge.respond_refresh(id, token, true));
            assert!(!f.bridge.refresh_armed(id));
            assert_eq!(f.engine.snapshot_one(id).unwrap().url, original);
            stream = std::net::TcpStream::connect(f.base.trim_start_matches("http://")).unwrap();
        }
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
        let url = file_server_with_size(BODY, None);
        let f = fixture(BridgeMode::Ask);
        let (status, body) = post(
            &f,
            json!({
                "url": url,
                "headers": [["Cookie", "token=1"]],
                "referrer": "https://example.test/",
                "source_page": "https://example.test/downloads?id=1#file",
                "filename": "browser-name.pdf",
                "size": 10,
            }),
            None,
        );
        assert_eq!(status, 200, "{body}");
        assert!(body["id"].is_null());
        assert_eq!(body["size"], 10);
        let token = match f.bridge.try_recv() {
            Some(BridgeEvent::AskPending { token, url: u, headers, source_page, filename }) => {
                assert_eq!(u, url);
                assert_eq!(source_page.as_deref(), Some(REFRESH_PAGE));
                assert_eq!(filename.as_deref(), Some("browser-name.pdf"));
                assert_eq!(headers, vec![
                    ("Cookie".to_string(), "token=1".to_string()),
                    ("Referer".to_string(), "https://example.test/".to_string()),
                ]);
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
            pairing: Mutex::default(),
            refresh: Mutex::default(),
            next_token: AtomicU64::new(7),
            events: tx,
            wake: Box::new(|| {}),
        };
        drop(PendingAsk::begin(&shared, "https://example.test/a.zip", &[], None, None));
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
                .bearer_auth(f.bridge.pairing_token().unwrap())
                .header("content-type", "text/plain")
                .body(r#"{"url":"http://a/b"}"#)
                .send()
                .await
                .unwrap()
                .status();
            assert_eq!(text_plain, 415);
            let huge = client
                .post(format!("{}/tasks", f.base))
                .bearer_auth(f.bridge.pairing_token().unwrap())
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
