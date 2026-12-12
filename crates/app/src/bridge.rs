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
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, HOST, HeaderValue, ORIGIN, WWW_AUTHENTICATE};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;
use swoop_core::{
    AddOptions, BrowserDownload, Engine, LinkRefreshTarget, MAIN_QUEUE_ID, ProbeInfo, Store, TaskId, TaskSnapshot,
    TaskStatus,
};

use crate::aria2_rpc::protocol::{Action, AddUri, Backend, Download};
use tokio::runtime::Handle;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

pub const DEFAULT_PORT: u16 = 51230;
const PAIRING_KEY: &str = "bridge_pairing_token";
const MAX_BODY: usize = 64 * 1024;
/// 接管前的探测上限；扩展那边在等，超时就让浏览器自己下
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// 每个请求的请求头要在这么久内读完；空闲的 keep-alive 连接也按它关闭
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
/// 请求体读取上限
const BODY_TIMEOUT: Duration = Duration::from_secs(10);
/// Chromium 会在约 15 秒后释放文件名回调，留出识别下载和返回响应的时间。
const REFRESH_TIMEOUT: Duration = Duration::from_secs(10);
/// 询问模式下探测超过这么久还没结束，就先弹出新建对话框
const ASK_GRACE: Duration = Duration::from_millis(100);
/// 扩展声明 `await_user` 时，询问模式最多等用户在对话框里决定这么久；通过 /ping 告诉扩展
pub const ASK_WAIT: Duration = Duration::from_secs(120);
/// 停止桥接时等进行中的连接收尾的上限
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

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
        /// 浏览器交来的 Cookie，只对清单所在源生效；只在内存里，不持久化
        auth: swoop_media::MediaSessionAuth,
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
        source: BrowserDownload,
    },
    /// 询问模式：探测成功，对话框补上文件名和大小；提交时复用这次探测，不再请求一次
    Ask {
        token: u64,
        probe: ProbeInfo,
        /// 浏览器还拿着这次下载、在等用户决定时才有；丢弃即视为取消，浏览器继续下载
        reply: Option<AskReply>,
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

/// 询问模式下 aria2 RPC 交来的下载：对话框确认后经 `reply` 回传任务编号，丢弃即视为取消
pub struct RpcAsk {
    pub options: AddOptions,
    /// 提交时复用，不再请求一次
    pub probe: ProbeInfo,
    pub reply: oneshot::Sender<TaskId>,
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
        receive_rpc(&self.shared, request).await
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
    pairing: Mutex<Pairing>,
    refresh: Mutex<HashMap<TaskId, RefreshEntry>>,
    /// 连接桌面事件与异步请求的编号
    next_token: AtomicU64,
    /// 询问模式等用户决定的上限；测试里调短
    ask_wait: Duration,
    events: mpsc::Sender<BridgeEvent>,
    /// 有新事件时唤醒 UI（egui 空闲时不会自己重绘）
    wake: Box<dyn Fn() + Send + Sync>,
}

#[derive(Default)]
struct Pairing {
    token: Option<String>,
    last_ping: Option<SystemTime>,
    /// 相同令牌下已通过鉴权、仍在等待的交接请求。
    revoked: CancellationToken,
}

impl Pairing {
    fn accepts(&self, authorization: Option<&str>) -> bool {
        let Some(expected) = self.token.as_deref() else { return false };
        let Some(actual) = authorization.and_then(|v| v.strip_prefix("Bearer ")) else { return false };
        actual.len() == expected.len() && actual.bytes().zip(expected.bytes()).fold(0u8, |d, (a, b)| d | (a ^ b)) == 0
    }

    fn replace_token(&mut self, token: String) {
        self.revoked.cancel();
        *self = Self { token: Some(token), ..Default::default() };
    }

    fn reset(&mut self, store: &Store) -> anyhow::Result<()> {
        let token = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
        store.set_setting(PAIRING_KEY, &token)?;
        self.replace_token(token);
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
        self.shared.emit(BridgeEvent::RefreshFinished { id: self.id, token: self.token, result: self.result.take() });
    }
}

/// 浏览器还拿着下载、等用户在新建对话框里决定。`accept` 告诉扩展已由 Swoop 接手；
/// 不调用就丢弃（取消、撤下这条链接、关窗）等于拒绝，扩展让浏览器继续下载。
pub struct AskReply {
    sender: oneshot::Sender<TaskId>,
    deadline: Option<Instant>,
}

impl AskReply {
    /// 桥接还在等；等待超时或浏览器断开后为 false，这时浏览器已经自己在下，不能再建任务
    pub fn waiting(&self) -> bool {
        !self.sender.is_closed() && self.deadline.is_none_or(|end| Instant::now() < end)
    }

    /// 仅浏览器声明了交接时间预算时显示倒计时。
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    pub fn accept(self, id: TaskId) -> bool {
        self.waiting() && self.sender.send(id).is_ok()
    }

    #[cfg(test)]
    pub fn pair(deadline: Option<Instant>) -> (Self, oneshot::Receiver<TaskId>) {
        let (tx, rx) = oneshot::channel();
        (Self { sender: tx, deadline }, rx)
    }
}

/// 已通知 UI 弹出对话框、还没给出结果的一次询问；连接中断或桥接停止时补发 `AskWithdrawn`，
/// 对话框不会一直停在"正在获取文件信息"，也不会留下浏览器已经自己在下的链接
struct PendingAsk<'a> {
    shared: &'a Shared,
    stopped: &'a CancellationToken,
    revoked: &'a CancellationToken,
    token: u64,
    settled: bool,
}

impl<'a> PendingAsk<'a> {
    fn begin(
        shared: &'a Shared,
        stopped: &'a CancellationToken,
        revoked: &'a CancellationToken,
        url: &str,
        headers: &[(String, String)],
        source: BrowserDownload,
    ) -> Self {
        let token = shared.next_token.fetch_add(1, Ordering::Relaxed);
        shared.emit(BridgeEvent::AskPending { token, url: url.to_string(), headers: headers.to_vec(), source });
        Self { shared, stopped, revoked, token, settled: false }
    }

    /// 把探测结果交给对话框。带 `reply` 时还在等用户决定，之后由 `settle` / `withdraw` 收尾
    fn resolve(mut self, probe: ProbeInfo, reply: Option<AskReply>) -> Self {
        self.settled = reply.is_none();
        self.shared.emit(BridgeEvent::Ask { token: self.token, probe, reply });
        self
    }

    /// 用户已在对话框里决定，无需再撤下
    fn settle(mut self) {
        self.settled = true;
    }

    fn withdraw(mut self, reason: &str) {
        self.settled = true;
        self.shared.emit(BridgeEvent::AskWithdrawn { token: self.token, reason: reason.to_string() });
    }
}

impl Drop for PendingAsk<'_> {
    fn drop(&mut self) {
        if !self.settled {
            let reason = if self.stopped.is_cancelled() {
                swoop_i18n::tr!("浏览器集成已关闭")
            } else if self.revoked.is_cancelled() {
                swoop_i18n::tr!("配对令牌已重置")
            } else {
                swoop_i18n::tr!("浏览器已断开连接")
            };
            self.shared.emit(BridgeEvent::AskWithdrawn { token: self.token, reason: reason.into() });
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
            ask_wait: ASK_WAIT,
            events: tx,
            wake: Box::new(wake),
        });
        Self { handle, shared, events: rx, running: None }
    }

    /// 在指定端口启动（已在运行则先停掉），返回实际端口；端口被占用等错误返回可读文本。
    /// 绑定在调用线程同步完成，所以失败能立刻反馈给 UI。
    pub fn start(&mut self, port: u16) -> Result<u16, String> {
        self.stop();
        let std_listener = std::net::TcpListener::bind(("127.0.0.1", port)).map_err(|e| bind_error(port, &e))?;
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

    pub fn load_pairing_token(&self, store: &Store) -> anyhow::Result<()> {
        let mut pairing = self.shared.pairing.lock().unwrap();
        let token = store.get_setting(PAIRING_KEY)?;
        if let Some(token) = token.filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())) {
            if pairing.token.as_ref() != Some(&token) {
                pairing.replace_token(token);
                self.shared.refresh.lock().unwrap().clear();
            }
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
        let target = self
            .shared
            .engine
            .link_refresh_target(id)
            .ok_or_else(|| swoop_i18n::tr!("当前任务无法从浏览器刷新地址").to_string())?;
        let referrer = target.referrer.as_deref().and_then(normalize_http_url);
        let size = target.size.filter(|&size| size > 0);
        let (false, Some(referrer), Some(size)) = (target.file_name.is_empty(), referrer, size) else {
            return Err(swoop_i18n::tr!("缺少来源页或文件大小，请在下载属性中手动更新地址").into());
        };
        let candidate = RefreshCandidate { id, filename: target.file_name.clone(), size, referrer: referrer.clone() };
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
            shared.categories.lock().unwrap().placement(&directory, url, name)
        })
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 绑定失败的可读原因。Windows 上 Hyper-V、WSL、Docker 会把动态端口区的一段段端口保留下来，
/// 绑定这些端口返回 WSAEACCES（权限不足）而不是“已被占用”；这两种都顺带给出一个现在能用的端口
fn bind_error(port: u16, e: &std::io::Error) -> String {
    let reason = match e.kind() {
        std::io::ErrorKind::AddrInUse => swoop_i18n::trf!("端口 {port} 已被占用"),
        std::io::ErrorKind::PermissionDenied => {
            swoop_i18n::trf!("端口 {port} 被系统保留（Hyper-V、WSL 等会保留部分端口段）")
        }
        _ => return swoop_i18n::trf!("端口 {port}：{e}"),
    };
    match free_port_hint(port) {
        Some(free) => swoop_i18n::trf!("{reason}，建议改用 {free}"),
        None => reason,
    }
}

/// 在动态端口区（49152 起）之下找一个现在能绑定的端口；那里不会被系统随机分配或批量保留
fn free_port_hint(failed: u16) -> Option<u16> {
    (49_000..49_152)
        .rev()
        .filter(|candidate| *candidate != failed)
        .take(64)
        .find(|candidate| std::net::TcpListener::bind(("127.0.0.1", *candidate)).is_ok())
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
            let stopped = cancel.clone();
            let svc = service_fn(move |req| handle(shared.clone(), port, stopped.clone(), req));
            // 超时按请求计：请求头 HEADER_TIMEOUT（也关闭空闲的 keep-alive 连接）、请求体 BODY_TIMEOUT、
            // 探测 PROBE_TIMEOUT、等用户 ASK_WAIT；不给整条连接设寿命，复用连接的探测不会被半路截断
            let conn = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(HEADER_TIMEOUT)
                .serve_connection(TokioIo::new(stream), svc);
            let mut conn = std::pin::pin!(conn);
            tokio::select! {
                _ = conn.as_mut() => {}
                _ = cancel.cancelled() => {
                    // 停止后旧连接不再接收任务：进行中的请求已由 handle 回 503，回完即关
                    conn.as_mut().graceful_shutdown();
                    let _ = tokio::time::timeout(SHUTDOWN_GRACE, conn).await;
                }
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
    port: u16,
    stopped: CancellationToken,
    req: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let header = |name| req.headers().get(name).map(|v: &HeaderValue| v.to_str().unwrap_or(""));
    if let Err(reason) = authorize(header(HOST), header(ORIGIN), port) {
        tracing::warn!(host = ?header(HOST), origin = ?header(ORIGIN), "拒绝桥接请求: {reason}");
        return Ok(error(StatusCode::FORBIDDEN, reason));
    }
    if stopped.is_cancelled() {
        return Ok(error(StatusCode::SERVICE_UNAVAILABLE, swoop_i18n::tr!("浏览器集成已关闭")));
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
                    "media_cookies": true,
                    "ask_wait_secs": shared.ask_wait.as_secs(),
                    "protocol": 2,
                    "paired": paired,
                    "refresh_pending": refresh_pending,
                }),
            )
        }
        // 关闭集成、切换端口或撤销配对时，同时中止请求体读取、探测和等待用户确认。
        (&Method::POST, "/tasks") => {
            let revoked = {
                let pairing = shared.pairing.lock().unwrap();
                if !pairing.accepts(header(AUTHORIZATION)) {
                    return Ok(pairing_required());
                }
                pairing.revoked.clone()
            };
            tokio::select! {
                biased;
                _ = stopped.cancelled() => error(StatusCode::SERVICE_UNAVAILABLE, swoop_i18n::tr!("浏览器集成已关闭")),
                _ = revoked.cancelled() => pairing_required(),
                resp = post_task(&shared, &stopped, &revoked, req) => resp,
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
        (&Method::POST, "/refresh") => tokio::select! {
            _ = stopped.cancelled() => error(StatusCode::SERVICE_UNAVAILABLE, swoop_i18n::tr!("浏览器集成已关闭")),
            resp = post_refresh(&shared, &stopped, req) => resp,
        },
        (_, "/ping" | "/tasks" | "/refresh") => error(StatusCode::METHOD_NOT_ALLOWED, swoop_i18n::tr!("不支持的方法")),
        _ => error(StatusCode::NOT_FOUND, swoop_i18n::tr!("未知路径")),
    };
    Ok(resp)
}

/// 协议字段见 `extension/src/api.ts`；测试里拒绝未知字段，扩展多发了桌面不认识的字段会被共享夹具测出来，
/// 发布版仍忽略未知字段以兼容更新的扩展
#[derive(Deserialize)]
#[cfg_attr(test, serde(deny_unknown_fields))]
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
    /// 媒体清单的浏览器 Cookie（带作用域），只在 `media` 存在时使用
    #[serde(default)]
    media_cookies: Vec<MediaCookie>,
    /// 浏览器还拿着这次下载：询问模式下等用户确认或取消再回答，取消回 409 让浏览器继续下
    #[serde(default)]
    await_user: bool,
    /// Chromium 文件名回调的剩余预算，含探测和用户确认。省略时仍按各阶段原有上限等待。
    #[serde(default, rename = "handoff_timeout_ms", deserialize_with = "handoff_timeout")]
    handoff_timeout: Option<Duration>,
}

// 字段缺省和非法值必须区分，尤其不能把显式 null 当作可以等待 120 秒。
fn handoff_timeout<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<Duration>, D::Error> {
    let ms = u64::deserialize(de)?;
    if ms > 13_000 {
        return Err(serde::de::Error::invalid_value(
            serde::de::Unexpected::Unsigned(ms),
            &"handoff_timeout_ms <= 13000",
        ));
    }
    Ok(Some(Duration::from_millis(ms)))
}

#[derive(Deserialize)]
#[cfg_attr(test, serde(deny_unknown_fields))]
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

#[derive(Deserialize)]
#[cfg_attr(test, serde(deny_unknown_fields))]
struct MediaCookie {
    name: String,
    value: String,
    path: String,
    #[serde(default)]
    secure: bool,
    /// Unix 秒；会话 Cookie 没有
    #[serde(default)]
    expires: Option<f64>,
}

/// 浏览器 Cookie 只授予清单所在的精确源，路径、Secure 与过期时间由媒体下载按请求逐一核对。
/// 浏览器照常保存、发送的 Cookie 有些没法安全地原样发出（值里有空格、逗号、引号或非 ASCII），
/// 这类以及超出数量和总长上限的逐条丢弃，不连累同一站点的登录 Cookie
fn media_auth(url: &str, cookies: &[MediaCookie]) -> Result<swoop_media::MediaSessionAuth, String> {
    let scoped = swoop_media::admissible_cookies(cookies.iter().map(|cookie| {
        swoop_media::ScopedCookie {
            name: cookie.name.clone(),
            value: cookie.value.clone(),
            path: cookie.path.clone(),
            secure: cookie.secure,
            expires_at: cookie
                .expires
                .and_then(|secs| Duration::try_from_secs_f64(secs).ok())
                .and_then(|after| UNIX_EPOCH.checked_add(after)),
        }
    }));
    if scoped.is_empty() {
        return Ok(swoop_media::MediaSessionAuth::default());
    }
    let origin = url::Url::parse(url).map_err(|_| swoop_i18n::tr!("媒体地址无效"))?.origin().ascii_serialization();
    let rejected = |error: swoop_media::MediaError| swoop_i18n::trf!("浏览器 Cookie 无法用于媒体下载：{error}");
    let origin = swoop_media::OriginCredentials::new(&origin, None, scoped).map_err(rejected)?;
    swoop_media::MediaSessionAuth::new(vec![origin]).map_err(rejected)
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
    let body = tokio::time::timeout(BODY_TIMEOUT, Limited::new(req.into_body(), MAX_BODY).collect())
        .await
        .map_err(|_| (StatusCode::REQUEST_TIMEOUT, swoop_i18n::tr!("请求体读取超时").to_string()))?
        .map_err(|_| (StatusCode::PAYLOAD_TOO_LARGE, swoop_i18n::tr!("请求体过大或读取失败").into()))?;
    serde_json::from_slice(&body.to_bytes()).map_err(|e| (StatusCode::BAD_REQUEST, swoop_i18n::trf!("请求体无效：{e}")))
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
        let entry = entries
            .get(&task.id)
            .filter(|entry| entry.approval.as_ref().is_some_and(|approval| approval.token == pending.token));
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

fn handoff_expired(pending: Option<PendingAsk<'_>>) -> Response<Full<Bytes>> {
    let reason = swoop_i18n::tr!("等待确认超时，已交回浏览器下载");
    if let Some(pending) = pending {
        pending.withdraw(reason);
    }
    error(StatusCode::CONFLICT, reason)
}

async fn post_task(
    shared: &Shared,
    stopped: &CancellationToken,
    revoked: &CancellationToken,
    req: Request<Incoming>,
) -> Response<Full<Bytes>> {
    let received = Instant::now();
    let task: TaskRequest = match read_json(req).await {
        Ok(task) => task,
        Err((status, reason)) => return error(status, &reason),
    };
    let deadline = task.handoff_timeout.map(|budget| received + budget);
    let expired = || deadline.is_some_and(|end| Instant::now() >= end);
    let cap = |limit: Duration| {
        let end = Instant::now() + limit;
        deadline.map_or(end, |d| d.min(end))
    };
    if expired() {
        return handoff_expired(None);
    }
    let mut headers = task.headers;
    add_referrer(&mut headers, task.referrer);

    if task.media.is_some() {
        let source = swoop_media::MediaSource { url: task.url, headers };
        if let Err(reason) = source.validate() {
            return error(StatusCode::UNPROCESSABLE_ENTITY, &reason.to_string());
        }
        let auth = match media_auth(&source.url, &task.media_cookies) {
            Ok(auth) => auth,
            Err(reason) => return error(StatusCode::UNPROCESSABLE_ENTITY, &reason),
        };
        let name = crate::ui::media::suggested_name(&source.url);
        if expired() {
            return handoff_expired(None);
        }
        shared.emit(BridgeEvent::Media { source, auth });
        return reply(StatusCode::OK, json!({ "id": null, "file_name": name, "size": null }));
    }
    headers.extend(redirect_cookie_headers(&task.url, &task.redirect_cookies));
    let source_page = task.source_page.as_deref().and_then(normalize_http_url);
    let filename = task.filename.filter(|name| {
        !name.is_empty()
            && !matches!(name.as_str(), "." | "..")
            && !name.contains(['/', '\\'])
            && !name.chars().any(char::is_control)
    });
    let source = BrowserDownload { source_page, file_name: filename, size: task.size.filter(|&size| size > 0) };
    let mode = *shared.mode.lock().unwrap();
    let started = Instant::now();
    let (pending, probed) = {
        let mut probe = std::pin::pin!(tokio::time::timeout_at(
            cap(PROBE_TIMEOUT).into(),
            shared.engine.probe_url(&task.url, &headers)
        ));
        // 探测要再请求一次服务器，可能要好几秒；询问模式下没能马上结束就先把对话框弹出来，用户不必干等。
        // 链接或请求头不合法会立刻失败，这种不弹，免得对话框一闪而过
        let early = match mode {
            BridgeMode::Ask => tokio::time::timeout(ASK_GRACE, &mut probe).await.ok(),
            BridgeMode::Silent => None,
        };
        let pending = (mode == BridgeMode::Ask && matches!(early, None | Some(Ok(Ok(_)))))
            .then(|| PendingAsk::begin(shared, stopped, revoked, &task.url, &headers, source.clone()));
        let probed = match early {
            Some(probed) => probed,
            None => probe.await,
        };
        (pending, probed)
    };
    tracing::info!(elapsed_ms = started.elapsed().as_millis() as u64, "浏览器下载探测结束");
    if expired() {
        return handoff_expired(pending);
    }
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
    let size = info.size.or(source.size);
    tracing::info!(name = %info.file_name, ?size, "收到浏览器下载");

    match mode {
        BridgeMode::Silent => {
            let dir = shared.dir.lock().unwrap().clone();
            let dir = shared.categories.lock().unwrap().target(&dir, &task.url, Some(&info.file_name));
            // 复用刚才的探测，少请求一次：一次性/限次链接经不起反复请求
            // 目录已经按探测到的文件名选好，不需要引擎再归类
            let options = AddOptions { url: task.url, dir, headers, ..Default::default() };
            if expired() {
                return handoff_expired(None);
            }
            match shared.engine.enqueue_browser_download(options, MAIN_QUEUE_ID, source, Some(info.clone())) {
                Ok(id) => {
                    shared.emit(BridgeEvent::Added { id, file_name: info.file_name.clone(), rpc: false });
                    reply(StatusCode::OK, json!({ "id": id.0, "file_name": info.file_name, "size": size }))
                }
                Err(e) => error(StatusCode::UNPROCESSABLE_ENTITY, &e.to_string()),
            }
        }
        BridgeMode::Ask => {
            let accepted = |id: Option<TaskId>| {
                reply(StatusCode::OK, json!({ "id": id.map(|id| id.0), "file_name": info.file_name, "size": size }))
            };
            let Some(pending) = pending else { return accepted(None) };
            if !task.await_user {
                // 旧扩展或手动提交：浏览器那边没有下载要放回，对话框交给用户后立即回答
                pending.resolve(info.clone(), None);
                return accepted(None);
            }
            let (sender, rx) = oneshot::channel();
            let end = cap(shared.ask_wait);
            let reply = AskReply { sender, deadline: deadline.map(|_| end) };
            let pending = pending.resolve(info.clone(), Some(reply));
            let handed_back = swoop_i18n::tr!("已在 Swoop 中取消，交回浏览器下载");
            match tokio::time::timeout_at(end.into(), rx).await {
                Ok(Ok(id)) => {
                    pending.settle();
                    accepted(Some(id))
                }
                Ok(Err(_)) if !expired() => {
                    pending.settle();
                    error(StatusCode::CONFLICT, handed_back)
                }
                _ => handoff_expired(Some(pending)),
            }
        }
    }
}

/// aria2 RPC 交来的下载：与浏览器交接共用探测、分类和询问模式，但调用方不持有下载，
/// 没有 MIME / 大小可核对，也不需要"交回浏览器"；询问模式下等用户在新建对话框里确认。
async fn receive_rpc(shared: &Shared, request: AddUri) -> Result<TaskId, String> {
    let AddUri { url, headers, dir, out } = request;
    let probed = tokio::time::timeout(PROBE_TIMEOUT, shared.engine.probe_url(&url, &headers)).await;
    let info = match probed {
        Ok(Ok(info)) => info,
        Ok(Err(e)) => return Err(swoop_i18n::trf!("探测失败：{e}")),
        Err(_) => return Err(swoop_i18n::tr!("探测超时").to_string()),
    };
    let name = out.clone().unwrap_or_else(|| info.file_name.clone());
    tracing::info!(name = %name, size = ?info.size, "收到 aria2 RPC 下载");
    // 文件名已由探测或 out 确定，直接在这里归类，不需要引擎再按响应选目录
    let dir = dir.unwrap_or_else(|| {
        let base = shared.dir.lock().unwrap().clone();
        shared.categories.lock().unwrap().target(&base, &url, Some(&name))
    });
    let mode = *shared.mode.lock().unwrap();
    match mode {
        BridgeMode::Silent => {
            let options = AddOptions { url, dir, file_name: out, headers, ..Default::default() };
            let id = shared.engine.add_probed(options, info).map_err(|e| e.to_string())?;
            shared.emit(BridgeEvent::Added { id, file_name: name, rpc: true });
            Ok(id)
        }
        BridgeMode::Ask => {
            let options = AddOptions { url, dir, file_name: Some(name), headers, ..Default::default() };
            let (reply, answer) = oneshot::channel();
            shared.emit(BridgeEvent::RpcAsk(RpcAsk { options, probe: info, reply }));
            answer.await.map_err(|_| "Download cancelled".to_string())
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
        counted_file_server(body).0
    }

    /// 同 `file_server`，另外返回收到的请求数
    fn counted_file_server(body: &'static [u8]) -> (String, Arc<AtomicU64>) {
        file_server_with_size(body, Some(body.len()))
    }

    fn file_server_with_size(body: &'static [u8], size: Option<usize>) -> (String, Arc<AtomicU64>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/f/report.pdf", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicU64::new(0));
        let counter = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                counter.fetch_add(1, Ordering::SeqCst);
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
        (url, requests)
    }

    struct Fixture {
        rt: tokio::runtime::Runtime,
        engine: Arc<Engine>,
        bridge: Bridge,
        store: Store,
        base: String,
        dir: tempfile::TempDir,
    }

    // 桥接与下载夹具都只访问回环地址，避免把测试令牌和 Cookie 交给系统代理。
    fn local_client() -> reqwest::Client {
        reqwest::Client::builder().no_proxy().build().unwrap()
    }

    fn fixture(mode: BridgeMode) -> Fixture {
        fixture_with(mode, ASK_WAIT)
    }

    fn fixture_with(mode: BridgeMode, ask_wait: Duration) -> Fixture {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let engine = Arc::new(Engine::new(rt.handle().clone(), Config::default()));
        engine
            .set_network_policy(swoop_core::NetworkPolicy { use_system_proxy: false, retries: 0, ..Default::default() })
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut bridge = Bridge::new(rt.handle().clone(), engine.clone(), mode, dir.path().to_path_buf(), || {});
        Arc::get_mut(&mut bridge.shared).unwrap().ask_wait = ask_wait;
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

    /// 与扩展共用的协议夹具：扩展测试断言自己发出的请求等于这些样例，这里断言桌面认得每个字段、回得出约定的形状
    fn protocol() -> serde_json::Value {
        serde_json::from_str(include_str!("../../../extension/test-fixtures/bridge-protocol.json")).unwrap()
    }

    fn post(f: &Fixture, body: serde_json::Value, origin: Option<&str>) -> (u16, serde_json::Value) {
        let mut req = local_client()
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
        let client = local_client();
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
            if paired {
                for (key, value) in protocol()["ping"].as_object().unwrap() {
                    assert_eq!(&body[key], value, "/ping 的 {key} 与协议夹具不一致");
                }
            }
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
        let revoked = pairing.revoked.clone();
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER deny_reset BEFORE UPDATE ON settings BEGIN SELECT RAISE(ABORT,'denied'); END",
            )
            .unwrap();
        assert!(pairing.reset(&store).is_err());
        assert!(!revoked.is_cancelled());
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
        let client = local_client();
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
        let url = file_server(REFRESH_BODY);
        let id = f
            .engine
            .enqueue_browser_download(
                AddOptions {
                    url: url.clone(),
                    dir: f.dir.path().to_path_buf(),
                    headers: vec![("Referer".into(), "https://example.test/".into())],
                    ..Default::default()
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
            )
            .unwrap();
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
        local_client()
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
        let client = local_client();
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
            client
                .get(format!("{}/refresh", f.base))
                .bearer_auth(f.bridge.pairing_token().unwrap())
                .header(ORIGIN, "https://evil.example"),
        );
        assert_eq!(status, 403);
        let (_, ping) = execute(&f, client.get(format!("{}/ping", f.base)));
        assert_ne!(ping["refresh_pending"], true);
        let (_, ping) =
            execute(&f, client.get(format!("{}/ping", f.base)).bearer_auth(f.bridge.pairing_token().unwrap()));
        assert_eq!(ping["refresh_pending"], true);
        assert!(f.bridge.try_recv().is_none());
    }

    #[test]
    fn refresh_requires_an_armed_task_and_matching_browser_metadata() {
        let f = fixture(BridgeMode::Silent);
        let (id, original) = failed_browser_task(&f);
        let client = local_client();
        let url = "https://example.test/tokenized/report.pdf?token=new";
        let body = refresh_body(id, url);
        let get = || client.get(format!("{}/refresh", f.base)).bearer_auth(f.bridge.pairing_token().unwrap());
        assert_eq!(execute(&f, get()), (200, json!({"candidates": []})));
        assert_eq!(execute(&f, refresh_request(&f, &body)).0, 409);
        assert_eq!(f.bridge.arm_refresh(id).unwrap(), REFRESH_PAGE);
        assert_eq!(
            execute(&f, get()),
            (
                200,
                json!({"candidates": [{"id": id.0, "filename": "report.pdf", "size": REFRESH_BODY.len(), "referrer": REFRESH_PAGE}]})
            ),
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
        let candidates =
            local_client().get(format!("{}/refresh", f.base)).bearer_auth(f.bridge.pairing_token().unwrap());
        let (status, response) = execute(&f, candidates);
        assert_eq!(status, 200);
        assert_eq!(response["candidates"].as_array().unwrap().len(), 1);

        f.bridge.arm_refresh(another).unwrap();
        let body = refresh_body(id, "https://example.test/new/report.pdf");
        let (status, response) = execute(&f, refresh_request(&f, &body));
        assert_eq!(status, 409);
        assert_eq!(
            response["error"],
            swoop_i18n::tr!("有多个待刷新的任务符合本次下载，请在 Swoop 中只保留一个待刷新任务")
        );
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
        assert!(
            matches!(next_bridge_event(&f), BridgeEvent::RefreshFinished { id: finished, token: t, result: Some(Ok(())) } if finished == id && t == token)
        );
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
        assert!(
            matches!(next_bridge_event(&f), BridgeEvent::RefreshFinished { token: t, result: None, .. } if t == token)
        );
        assert_eq!(f.engine.snapshot_one(id).unwrap().url, original);
        assert!(!f.bridge.refresh_armed(id));
    }

    #[test]
    fn refresh_disconnect_reset_and_stop_withdraw_pending_confirmation() {
        let mut f = fixture(BridgeMode::Silent);
        let (id, original) = failed_browser_task(&f);
        let body = refresh_body(id, "https://example.test/new/report.pdf").to_string();
        for reason in ["disconnect", "reset", "stop"] {
            f.bridge.arm_refresh(id).unwrap();
            let mut stream = std::net::TcpStream::connect(f.base.trim_start_matches("http://")).unwrap();
            write!(
                stream,
                "POST /refresh HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                f.base.trim_start_matches("http://"),
                f.bridge.pairing_token().unwrap(),
                body.len(),
                body,
            ).unwrap();
            let BridgeEvent::RefreshProposed { token, .. } = next_bridge_event(&f) else {
                panic!("应请求用户确认地址");
            };
            match reason {
                "disconnect" => stream.shutdown(std::net::Shutdown::Both).unwrap(),
                "reset" => f.bridge.reset_pairing_token(&f.store).unwrap(),
                "stop" => f.bridge.stop(),
                _ => unreachable!(),
            }
            assert!(
                matches!(next_bridge_event(&f), BridgeEvent::RefreshFinished { id: finished, token: t, result: None } if finished == id && t == token)
            );
            assert!(!f.bridge.respond_refresh(id, token, true));
            assert!(!f.bridge.refresh_armed(id));
            assert_eq!(f.engine.snapshot_one(id).unwrap().url, original);
        }
    }

    #[test]
    fn protocol_fixture_requests_are_understood() {
        let protocol = protocol();
        for (name, request) in protocol["requests"].as_object().unwrap() {
            let task: TaskRequest = serde_json::from_value(request.clone())
                .unwrap_or_else(|error| panic!("夹具请求 {name} 含桌面不认识的字段：{error}"));
            if task.media.is_some() {
                assert!(!media_auth(&task.url, &task.media_cookies).unwrap().is_empty(), "{name}");
            }
            if !task.redirect_cookies.is_empty() {
                assert_eq!(redirect_cookie_headers(&task.url, &task.redirect_cookies).len(), 1, "{name}");
            }
        }
        assert_eq!(protocol["requests"]["auto"]["await_user"], true);
        assert_eq!(protocol["requests"]["auto"]["handoff_timeout_ms"], 13_000);
        assert!(protocol["requests"]["auto_redirect"].get("handoff_timeout_ms").is_none());
        let refresh: RefreshRequest = serde_json::from_value(protocol["refresh_request"].clone()).unwrap();
        assert!(!refresh.filename.is_empty());
        assert_eq!(normalize_http_url(&refresh.source_page).as_deref(), Some(refresh.source_page.as_str()));
        assert_eq!(redirect_cookie_headers(&refresh.url, &refresh.redirect_cookies).len(), 1);
        let declined = &protocol["responses"]["declined"];
        assert_eq!(declined["status"], StatusCode::CONFLICT.as_u16());
        assert_eq!(declined["body"]["error"], swoop_i18n::tr!("已在 Swoop 中取消，交回浏览器下载"));
    }

    #[test]
    fn media_cookies_become_origin_scoped_session_auth() {
        let cookie = |name: &str, value: &str| MediaCookie {
            name: name.into(),
            value: value.into(),
            path: "/".into(),
            secure: true,
            expires: Some(1e30),
        };
        let auth = media_auth("https://cdn.example.test/v/master.m3u8", &[cookie("session", "a")]).unwrap();
        assert!(!auth.is_empty());
        assert!(media_auth("https://cdn.example.test/m.m3u8", &[]).unwrap().is_empty());
        // 无法安全发送的 Cookie 逐条丢弃，不连累同一站点的其它 Cookie
        assert!(media_auth("https://cdn.example.test/m.m3u8", &[cookie("bad name", "a")]).unwrap().is_empty());
        assert!(media_auth("https://cdn.example.test/m.m3u8", &[cookie("s", "a\r\nX: y")]).unwrap().is_empty());
        let consent = cookie("cookieyes-consent", "consentid:abc,consent:yes");
        assert!(!media_auth("https://cdn.example.test/m.m3u8", &[consent, cookie("session", "a")]).unwrap().is_empty());
        let crowded: Vec<_> = (0..100).map(|i| cookie(&format!("c{i}"), "v")).collect();
        assert!(!media_auth("https://cdn.example.test/m.m3u8", &crowded).unwrap().is_empty());

        let f = fixture(BridgeMode::Silent);
        let (status, body) = post(&f, protocol()["requests"]["media"].clone(), Some("chrome-extension://abc"));
        assert_eq!(status, 200, "{body}");
        match f.bridge.try_recv() {
            Some(BridgeEvent::Media { source, auth }) => {
                assert!(source.headers.iter().all(|(name, _)| !name.eq_ignore_ascii_case("cookie")));
                assert!(!auth.is_empty());
            }
            _ => panic!("应收到带 Cookie 的媒体事件"),
        }
        // 同一清单还带着一条值里有逗号的 Cookie（同意横幅常见）：丢掉这一条，交接照常成功
        let mut mixed = protocol()["requests"]["media"].clone();
        mixed["media_cookies"].as_array_mut().unwrap().push(json!({ "name": "consent", "value": "a, b", "path": "/" }));
        let (status, body) = post(&f, mixed, None);
        assert_eq!(status, 200, "{body}");
        assert!(matches!(f.bridge.try_recv(), Some(BridgeEvent::Media { auth, .. }) if !auth.is_empty()));
        let mut invalid = protocol()["requests"]["media"].clone();
        invalid["media_cookies"][0]["value"] = json!("a;b");
        let (status, body) = post(&f, invalid, None);
        assert_eq!(status, 200, "{body}");
        assert!(matches!(f.bridge.try_recv(), Some(BridgeEvent::Media { auth, .. }) if auth.is_empty()));
    }

    #[test]
    fn reserved_port_error_names_the_cause_and_a_free_port() {
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let message = bind_error(51230, &denied);
        assert!(message.contains("51230") && message.contains("保留"), "{message}");
        let free: u16 = message.rsplit(' ').next().unwrap().parse().unwrap();
        assert!(free < 49_152);
        assert!(bind_error(1, &std::io::Error::other("x")).contains("x"));
    }

    /// 询问模式 + await_user：在后台线程提交（它会一直等到用户决定），返回探测事件和等待中的结果
    fn post_awaiting(
        f: &Fixture,
        url: &str,
    ) -> (std::thread::JoinHandle<(u16, serde_json::Value)>, u64, ProbeInfo, Option<AskReply>) {
        let base = f.base.clone();
        let pairing_token = f.bridge.pairing_token().unwrap();
        let body = json!({ "url": url, "headers": [["Cookie", "token=1"]], "await_user": true });
        let waiting = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async {
                let resp = local_client()
                    .post(format!("{base}/tasks"))
                    .bearer_auth(pairing_token)
                    .header("content-type", "application/json")
                    .body(body.to_string())
                    .send()
                    .await
                    .unwrap();
                let status = resp.status().as_u16();
                (status, serde_json::from_slice(&resp.bytes().await.unwrap()).unwrap_or_default())
            })
        });
        let until = Instant::now();
        let event = loop {
            match f.bridge.try_recv() {
                Some(BridgeEvent::AskPending { .. }) => continue,
                Some(event) => break event,
                None => {
                    assert!(until.elapsed() < Duration::from_secs(10), "没有收到 Ask 事件");
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        };
        let BridgeEvent::Ask { token, probe, reply } = event else { panic!("应收到 Ask 事件") };
        (waiting, token, probe, reply)
    }

    #[test]
    fn ask_mode_waits_for_user_and_reuses_the_probe() {
        static BODY: &[u8] = b"one-time download body";
        let (url, requests) = counted_file_server(BODY);
        let f = fixture(BridgeMode::Ask);
        let (waiting, _, probe, reply) = post_awaiting(&f, &url);
        let reply = reply.expect("await_user 时应附带等待中的应答");
        assert!(reply.waiting());
        assert_eq!(reply.deadline(), None);
        assert!(!waiting.is_finished(), "用户决定前不应回答扩展");
        assert_eq!(requests.load(Ordering::SeqCst), 1);

        // 对话框提交：带上探测结果加入队列，再告诉扩展已接手
        let options = AddOptions {
            url: url.clone(),
            dir: f.dir.path().to_path_buf(),
            file_name: None,
            headers: vec![("Cookie".into(), "token=1".into())],
            route_base: None,
            sha256: None,
        };
        let id = f.engine.enqueue_probed(options, swoop_core::MAIN_QUEUE_ID, probe).unwrap();
        assert!(reply.accept(id));
        let (status, body) = waiting.join().unwrap();
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["id"], id.0);
        let accepted = protocol()["responses"]["accepted"]["body"].clone();
        let keys = |value: &serde_json::Value| value.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
        assert_eq!(keys(&body), keys(&accepted));
        let t0 = Instant::now();
        while f.engine.snapshot_one(id).unwrap().status != TaskStatus::Completed {
            assert!(t0.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(requests.load(Ordering::SeqCst), 2, "探测 1 次 + 下载 1 次，提交时不再探测");
        assert!(f.bridge.try_recv().is_none());
    }

    #[test]
    fn cancelling_the_dialog_hands_the_download_back_to_the_browser() {
        let url = file_server(b"0123456789");
        let f = fixture(BridgeMode::Ask);
        let (waiting, _, _, reply) = post_awaiting(&f, &url);
        drop(reply);
        let (status, body) = waiting.join().unwrap();
        assert_eq!(status, protocol()["responses"]["declined"]["status"], "{body}");
        assert!(f.engine.snapshot().is_empty());
        assert!(f.bridge.try_recv().is_none(), "用户自己取消的，不再撤一次");
    }

    #[test]
    fn unanswered_dialog_times_out_and_is_withdrawn() {
        let url = file_server(b"0123456789");
        let f = fixture_with(BridgeMode::Ask, Duration::from_millis(300));
        let (waiting, token, _, reply) = post_awaiting(&f, &url);
        let (status, _) = waiting.join().unwrap();
        assert_eq!(status, 409);
        assert!(!reply.unwrap().waiting(), "超时后对话框不能再建任务");
        assert!(matches!(f.bridge.try_recv(), Some(BridgeEvent::AskWithdrawn { token: t, .. }) if t == token));
    }

    #[test]
    fn expired_reply_cannot_accept_while_the_bridge_timer_is_still_pending() {
        let (sender, mut receiver) = oneshot::channel();
        let reply = AskReply { sender, deadline: Some(Instant::now()) };
        assert!(!reply.waiting());
        assert!(!reply.accept(TaskId(1)));
        assert_eq!(receiver.try_recv(), Err(oneshot::error::TryRecvError::Closed));
    }

    #[test]
    fn invalid_handoff_budgets_cannot_create_a_task() {
        let f = fixture(BridgeMode::Silent);
        let (url, requests) = counted_file_server(b"test");
        for budget in [json!(0), json!(-1), json!(0.1), json!("300"), json!(null), json!(13_001), json!(u64::MAX)] {
            let (status, _) = post(
                &f,
                json!({
                    "url": url,
                    "headers": [["Cookie", "token=1"]],
                    "await_user": true,
                    "handoff_timeout_ms": budget,
                }),
                None,
            );
            assert_eq!(status, if budget == 0 { 409 } else { 400 }, "{budget}");
        }
        assert_eq!(requests.load(Ordering::SeqCst), 0);
        assert!(f.engine.snapshot().is_empty());
        assert!(f.bridge.try_recv().is_none());
    }

    #[test]
    fn handoff_budget_cannot_extend_the_dialog_limit() {
        let limit = Duration::from_millis(100);
        let f = fixture_with(BridgeMode::Ask, limit);
        let request = local_client()
            .post(format!("{}/tasks", f.base))
            .bearer_auth(f.bridge.pairing_token().unwrap())
            .header(CONTENT_TYPE, "application/json")
            .body(
                json!({
                    "url": file_server(b"test"),
                    "headers": [["Cookie", "token=1"]],
                    "await_user": true,
                    "handoff_timeout_ms": 1_500,
                })
                .to_string(),
            );
        let result = f.rt.spawn(async move { request.send().await.unwrap() });
        assert!(matches!(next_bridge_event(&f), BridgeEvent::AskPending { .. }));
        let BridgeEvent::Ask { reply: Some(reply), .. } = next_bridge_event(&f) else {
            panic!("探测完成后应等待确认");
        };
        assert!(reply.deadline().unwrap() <= Instant::now() + limit);
        assert_eq!(f.rt.block_on(result).unwrap().status(), StatusCode::CONFLICT);
        assert!(matches!(f.bridge.try_recv(), Some(BridgeEvent::AskWithdrawn { .. })));
    }

    #[test]
    fn handoff_budget_expiring_during_probe_withdraws_the_pending_dialog() {
        let f = fixture(BridgeMode::Ask);
        // 接收连接但不回包，直到浏览器预算用尽。
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/test", listener.local_addr().unwrap());
        let (status, body) = post(
            &f,
            json!({
                "url": url,
                "await_user": true,
                "handoff_timeout_ms": 350,
            }),
            None,
        );
        assert_eq!(status, 409, "{body}");
        let Some(BridgeEvent::AskPending { token, .. }) = f.bridge.try_recv() else {
            panic!("探测超过宽限时间应先弹出对话框");
        };
        assert!(matches!(
            f.bridge.try_recv(),
            Some(BridgeEvent::AskWithdrawn { token: t, reason }) if t == token && reason == body["error"]
        ));
        assert!(f.bridge.try_recv().is_none());
        assert!(f.engine.snapshot().is_empty());
    }

    #[test]
    fn handoff_budget_is_shared_by_probe_and_dialog_and_rejects_late_answers() {
        let f = fixture_with(BridgeMode::Ask, Duration::from_secs(2));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/test", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let connected = Instant::now();
            let mut reader = BufReader::new(&stream);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                line.clear();
            }
            std::thread::sleep(Duration::from_millis(150));
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ntest").unwrap();
            connected
        });
        let budget = Duration::from_millis(600);
        let (status, body) = post(
            &f,
            json!({
                "url": url,
                "await_user": true,
                "handoff_timeout_ms": budget.as_millis(),
            }),
            None,
        );
        assert_eq!(status, 409, "{body}");
        assert!(matches!(f.bridge.try_recv(), Some(BridgeEvent::AskPending { .. })));
        let Some(BridgeEvent::Ask { token, reply: Some(reply), .. }) = f.bridge.try_recv() else {
            panic!("探测完成后应等待确认");
        };
        let connected = server.join().unwrap();
        assert!(reply.deadline().unwrap() <= connected + budget, "探测耗时必须从确认时间中扣除");
        assert!(!reply.waiting());
        assert!(!reply.accept(TaskId(1)));
        assert!(matches!(f.bridge.try_recv(), Some(BridgeEvent::AskWithdrawn { token: t, .. }) if t == token));
        assert!(f.engine.snapshot().is_empty());
    }

    #[test]
    fn reset_withdraws_a_pending_ask_and_invalidates_its_reply() {
        let f = fixture(BridgeMode::Ask);
        let (waiting, token, _, reply) = post_awaiting(&f, &file_server(b"test"));
        let reply = reply.unwrap();
        f.bridge.reset_pairing_token(&f.store).unwrap();
        assert!(matches!(
            next_bridge_event(&f),
            BridgeEvent::AskWithdrawn { token: t, reason }
            if t == token && reason == swoop_i18n::tr!("配对令牌已重置")
        ));
        let (status, body) = waiting.join().unwrap();
        assert_eq!(status, 401);
        assert_eq!(body["code"], "pairing_required");
        assert!(!reply.waiting());
        assert!(f.engine.snapshot().is_empty());
    }

    #[test]
    fn stop_ends_waiting_requests_and_keep_alive_connections() {
        let url = file_server(b"0123456789");
        let mut f = fixture(BridgeMode::Ask);
        let client = local_client();
        let ping = format!("{}/ping", f.base);
        assert!(f.rt.block_on(client.get(&ping).send()).unwrap().status().is_success());
        let (waiting, token, _, reply) = post_awaiting(&f, &url);
        f.bridge.stop();
        let (status, _) = waiting.join().unwrap();
        assert_eq!(status, 503);
        assert!(!reply.unwrap().waiting());
        match f.bridge.try_recv() {
            Some(BridgeEvent::AskWithdrawn { token: t, reason }) => {
                assert_eq!(t, token);
                assert_eq!(reason, swoop_i18n::tr!("浏览器集成已关闭"));
            }
            _ => panic!("停止时应撤下等待中的对话框"),
        }
        // 连接池里的旧 keep-alive 连接已被关闭，不会再被服务
        std::thread::sleep(Duration::from_millis(100));
        assert!(f.rt.block_on(client.get(&ping).send()).is_err());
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
        let (url, _) = file_server_with_size(BODY, None);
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
            Some(BridgeEvent::AskPending { token, url: u, headers, source }) => {
                assert_eq!(u, url);
                assert_eq!(source.source_page.as_deref(), Some(REFRESH_PAGE));
                assert_eq!(source.file_name.as_deref(), Some("browser-name.pdf"));
                assert_eq!(source.size, Some(10));
                assert_eq!(
                    headers,
                    vec![
                        ("Cookie".to_string(), "token=1".to_string()),
                        ("Referer".to_string(), "https://example.test/".to_string()),
                    ]
                );
                token
            }
            _ => panic!("探测前应先收到 AskPending 事件"),
        };
        match f.bridge.try_recv() {
            Some(BridgeEvent::Ask { token: t, probe, reply }) => {
                assert_eq!(t, token);
                assert_eq!(probe.file_name, "report.pdf");
                assert_eq!(probe.size, None, "不能把浏览器提供的大小用作下载探测结果");
                assert!(reply.is_none(), "没声明 await_user 的旧扩展不等用户");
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
            ask_wait: ASK_WAIT,
            events: tx,
            wake: Box::new(|| {}),
        };
        let running = CancellationToken::new();
        drop(PendingAsk::begin(
            &shared,
            &running,
            &running,
            "https://example.test/a.zip",
            &[],
            BrowserDownload::default(),
        ));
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
            Some(BridgeEvent::Ask { probe, .. }) => {
                assert_eq!(probe.file_name, "archive.zip");
                assert_eq!(probe.size, Some(42));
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
            let client = local_client();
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
