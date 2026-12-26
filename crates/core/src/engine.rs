//! 任务调度与分段下载 worker。

use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::StatusCode;
use reqwest::header::{self, HeaderMap};
use tokio::runtime::Handle;
use tokio::sync::{Notify, broadcast};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::error::{Error, Result};
use crate::limiter::Limiter;
use crate::network::{NetworkPolicy, NetworkRuntime, retryable, wait_retry};
use crate::probe::{ProbeInfo, build_headers, probe_network};
use crate::queue::{MAIN_QUEUE_ID, QueueClock, QueueId, QueueRecord, SystemQueueClock};
use crate::quota::{Quota, QuotaPolicy, QuotaSnapshot};
use crate::segment::{SegmentMap, SegmentState};
use crate::store::{Store, TaskRecord};
use crate::task::{
    BrowserDownload, LinkRefreshTarget, SegmentSnapshot, TaskId, TaskProperties, TaskSnapshot, TaskStatus,
};
use crate::util::{open_resume_file, part_path, sanitize_file_name, write_at};
use crate::{FileConflictPolicy, FtpCredentials, FtpTaskOptions};

mod auth;
mod ftp;
mod queues;
mod sync;

pub(crate) use auth::issue_recorded;

/// 每个任务保留的速度采样数（每秒一个），即速度曲线覆盖的秒数
pub const SPEED_HISTORY_LEN: usize = 120;
/// 每个任务允许的最大连接数。
pub const MAX_CONNECTIONS: usize = 32;
/// 事件通道保留的未读事件数。界面隐藏时每秒才读一次，批量暂停、继续上百个任务的状态事件要装得下。
const EVENT_CAPACITY: usize = 1024;
const MARK_OF_THE_WEB_KEY: &str = "mark_of_the_web";

#[derive(Clone, Debug)]
pub struct Config {
    /// 每个任务的最大连接数
    pub connections: usize,
    /// 分段下限（字节）；小于 2 倍此值的区段不再被窃取
    pub min_segment: u64,
    /// 每个区段的最大重试次数
    pub retries: u32,
    pub user_agent: String,
    /// 全局限速（字节/秒），0 为不限
    pub speed_limit: u64,
    pub connect_timeout: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            connections: 8,
            min_segment: 1024 * 1024,
            retries: 5,
            user_agent: format!("Swoop/{}", env!("CARGO_PKG_VERSION")),
            speed_limit: 0,
            connect_timeout: Duration::from_secs(15),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct AddOptions {
    pub url: String,
    pub dir: PathBuf,
    /// 不填则由探测结果决定
    pub file_name: Option<String>,
    /// 探测和每个区段请求都附加的头（如浏览器带来的 Cookie / Referer / User-Agent）；
    /// 其中的 User-Agent 覆盖 [`Config::user_agent`]，Range 等引擎自管的头会被忽略
    pub headers: Vec<(String, String)>,
    /// 有值表示 `dir` 只是暂定目录：首次探测拿到真实文件名和 Content-Type 后，
    /// 由 [`Engine::set_destination_router`] 设置的路由在这个基础目录下选定最终目录，只选一次。
    /// 指定了 `file_name` 的任务不重新选目录。
    pub route_base: Option<PathBuf>,
    /// 期望的 SHA-256（64 位十六进制，大小写与空白不限）；完成后校验，不符则任务失败并保留文件
    pub sha256: Option<String>,
}

/// 首次探测完成后交给保存目录路由的信息。
pub struct RouteInput<'a> {
    /// 任务地址（重定向之前）
    pub url: &'a Url,
    /// 探测得到的文件名：Content-Disposition 优先，缺扩展名时已按 Content-Type 补上
    pub file_name: &'a str,
    pub content_type: Option<&'a str>,
    pub base: &'a Path,
}

/// 返回最终保存目录；返回 `None` 时保留添加任务时的暂定目录。
pub type DestinationRouter = Arc<dyn Fn(&RouteInput<'_>) -> Option<PathBuf> + Send + Sync>;

/// 任务事件。订阅方读取不及时时最旧的事件会被丢弃（`Lagged`），所以这里只发状态和属性的变化；
/// 下载进度、速度不产生事件，由 [`Engine::snapshot`] 按需读取。
#[derive(Clone, Debug)]
pub enum Event {
    /// 状态或可编辑属性变了（开始探测、开始下载、暂停、地址或限速修改等）
    Changed(TaskId),
    Completed(TaskId),
    Failed(TaskId, String),
    Removed(TaskId),
    FileConflict(TaskId),
}

#[derive(Clone)]
pub struct Engine {
    inner: Arc<Inner>,
}

/// Prevents new work and scheduled starts while a caller performs an idle-only operation.
/// Dropping the guard resumes admission; commit keeps this engine quiescent until shutdown.
pub struct Quiescence {
    inner: Arc<Inner>,
    committed: bool,
}
impl Quiescence {
    pub fn commit(mut self) {
        self.committed = true;
    }
}
impl Drop for Quiescence {
    fn drop(&mut self) {
        if !self.committed {
            let _tasks = self.inner.tasks.lock().unwrap();
            self.inner.quiescent.store(false, Ordering::Release);
            self.inner.queue_wake.notify_one();
        }
    }
}

struct Inner {
    handle: Handle,
    network: Mutex<NetworkRuntime>,
    file_conflict_policy: Mutex<FileConflictPolicy>,
    mark_of_the_web: AtomicBool,
    ftp_defaults: Mutex<FtpTaskOptions>,
    target_registry: crate::TargetRegistry,
    destination_router: Mutex<Option<DestinationRouter>>,
    tasks: Mutex<BTreeMap<TaskId, Entry>>,
    quiescent: AtomicBool,
    next_id: AtomicU64,
    events: broadcast::Sender<Event>,
    limiter: Arc<Limiter>,
    quota: Arc<Quota>,
    connections: AtomicUsize,
    config: Config,
    store: Option<Arc<Store>>,
    queues: Mutex<BTreeMap<QueueId, QueueRecord>>,
    queue_clock: Arc<dyn QueueClock>,
    queue_wake: Arc<Notify>,
    run_slots: Mutex<BTreeMap<TaskId, QueueId>>,
}

struct Entry {
    shared: Arc<TaskShared>,
    cancel: CancellationToken,
    running: bool,
    run_queue: Option<QueueId>,
    connections: usize,
}

struct RunStatus {
    status: TaskStatus,
    generation: u64,
}

struct TaskShared {
    id: TaskId,
    url: Url,
    /// 原样保留用于持久化；请求时用解析好的 `header_map`
    headers: Vec<(String, String)>,
    header_map: HeaderMap,
    browser_source: Mutex<BrowserDownload>,
    description: Mutex<String>,
    /// 规范化后的期望 SHA-256（小写十六进制）
    sha256: Mutex<Option<String>>,
    limiter: Arc<Limiter>,
    source_changed: AtomicBool,
    sync_state: Mutex<crate::sync::SyncState>,
    /// 当次同步的验证器；不会持久化，取消后重新探测。
    sync_probe: Mutex<Option<ProbeInfo>>,
    /// 调用方刚探测过的结果（浏览器接管时桥接已探测一次），首次运行在有效期内直接用，
    /// 不再多发一次请求：一次性或限次的下载链接经不起反复请求。
    prefetched_probe: Mutex<Option<(Instant, ProbeInfo)>>,
    ftp_options: Mutex<Option<FtpTaskOptions>>,
    ftp_credentials: Mutex<Option<FtpCredentials>>,
    conflict_resolution: Mutex<Option<FileConflictPolicy>>,
    conflict_target: Mutex<Option<crate::platform::FileStamp>>,
    /// 首次探测前可能被保存目录路由改写一次，之后不再变化。
    dir: Mutex<PathBuf>,
    /// 还没按响应选过目录的任务记着基础目录；选定后清空。
    route_base: Mutex<Option<PathBuf>>,
    file_name: Mutex<String>,
    /// 未完成数据写在 `<文件名>.swoop`；完成改名后清除。旧任务为 false，直接写目标文件。
    part_file: AtomicBool,
    /// 移除任务时要求删除半成品；仍在收尾的运行退出时再清理一次自己创建的临时文件。
    discard: AtomicBool,
    user_named: bool,
    status: Mutex<RunStatus>,
    /// 同一任务的旧运行清理完文件与区段后，新运行才能开始；UI 不等待这把异步锁。
    run_lock: tokio::sync::Mutex<()>,
    /// 0 表示未知
    total: AtomicU64,
    downloaded: AtomicU64,
    /// f64 bits
    speed: AtomicU64,
    resumable: AtomicBool,
    etag: Mutex<Option<String>>,
    /// 本次运行认定的远端实体，每个区段响应都要与它一致；只在内存里，每次运行由探测结果重建。
    entity: Mutex<EntityValidators>,
    /// 上一次运行中途发现远端换了版本：下一次运行丢弃旧片段，改用单连接整体下载，保证得到同一个版本。
    entity_changed: AtomicBool,
    /// 本次运行对弱验证器（Last-Modified、弱 ETag）的态度，取值见 `WEAK_*`；每次运行重置。
    weak_validators: AtomicU8,
    segments: Mutex<SegmentMap>,
    created_at: SystemTime,
    completed_at: Mutex<Option<SystemTime>>,
    /// 最近的每秒吞吐（字节/秒），旧的在前；只在内存里，不落盘
    history: Mutex<VecDeque<f64>>,
}

/// 弱验证器与探测结果一致，或还没有出现过不一致。
const WEAK_TRUSTED: u8 = 0;
/// 有区段响应的弱验证器与探测结果不一致，等这一轮结束后改用单连接从头下载。
const WEAK_MISMATCH: u8 = 1;
/// 已经因此从头下载过一次：弱验证器在这台服务器上不稳定，本次运行不再比较它。
const WEAK_IGNORED: u8 = 2;

#[derive(Debug, PartialEq, Eq)]
enum EntityChange {
    Same,
    /// 两边都是强 ETag 且不同：内容确实不是同一份。
    Strong,
    /// 弱 ETag 不同。
    WeakEtag,
    /// 修改时间不同。
    Modified,
}

#[derive(Clone, Default)]
struct EntityValidators {
    etag: Option<String>,
    last_modified: Option<String>,
}

impl EntityValidators {
    fn of(headers: &HeaderMap) -> Self {
        let text = |name| headers.get(name).and_then(|value| value.to_str().ok()).map(str::to_owned);
        Self { etag: text(header::ETAG), last_modified: text(header::LAST_MODIFIED) }
    }

    /// 两边都给出同一种验证器且取值不同才算换了版本；缺失的验证器无法证明任何事。
    /// ETag 按弱比较（忽略 `W/` 前缀），两边都有 ETag 时不再看修改时间。
    fn compare(&self, response: &Self) -> EntityChange {
        fn opaque(etag: &str) -> &str {
            etag.strip_prefix("W/").unwrap_or(etag)
        }
        match (&self.etag, &response.etag) {
            (Some(expected), Some(actual)) if opaque(expected) == opaque(actual) => EntityChange::Same,
            (Some(expected), Some(actual)) if expected.starts_with("W/") || actual.starts_with("W/") => {
                EntityChange::WeakEtag
            }
            (Some(_), Some(_)) => EntityChange::Strong,
            _ => match (&self.last_modified, &response.last_modified) {
                (Some(expected), Some(actual)) if expected != actual => EntityChange::Modified,
                _ => EntityChange::Same,
            },
        }
    }
}

/// `Sun, 06 Nov 1994 08:49:37 GMT` 形式的 HTTP 日期，换成 Unix 秒。
fn http_date_secs(value: &str) -> Option<i64> {
    let mut parts = value.split_once(", ")?.1.split(' ');
    let day: i64 = parts.next()?.parse().ok()?;
    let name = parts.next()?;
    let month = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"]
        .iter()
        .position(|month| *month == name)? as i64
        + 1;
    let year: i64 = parts.next()?.parse().ok()?;
    let mut clock = parts.next()?.split(':').map(|field| field.parse::<i64>().ok());
    let (hour, minute, second) = (clock.next()??, clock.next()??, clock.next()??);
    if parts.next() != Some("GMT") || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    // 以 3 月为一年之始的天数换算，闰日落在年末。
    let (year, shifted) = if month <= 2 { (year - 1, month + 9) } else { (year, month - 3) };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let day_of_year = (153 * shifted + 2) / 5 + day - 1;
    let days = era * 146_097 + year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year - 719_468;
    Some(days * 86_400 + hour * 3600 + minute * 60 + second)
}

/// 动态脚本常把 Last-Modified 写成应答时刻，每个响应都不一样：这样的修改时间不描述文件本身。
fn modified_when_served(headers: &HeaderMap) -> bool {
    let secs = |name| headers.get(name).and_then(|value| value.to_str().ok()).and_then(http_date_secs);
    matches!((secs(header::LAST_MODIFIED), secs(header::DATE)), (Some(modified), Some(served)) if (served - modified).abs() <= 2)
}

impl TaskShared {
    fn mark_paused(&self) -> bool {
        let mut state = self.status.lock().unwrap();
        if !state.status.is_active() && state.status != TaskStatus::FileConflict {
            return false;
        }
        state.status = TaskStatus::Paused;
        true
    }
    fn status(&self) -> TaskStatus {
        self.status.lock().unwrap().status.clone()
    }
    fn begin_run(&self) -> u64 {
        let mut state = self.status.lock().unwrap();
        state.generation += 1;
        state.status = TaskStatus::Queued;
        state.generation
    }
    fn queue_again(&self) {
        let mut state = self.status.lock().unwrap();
        state.generation += 1;
        state.status = TaskStatus::Queued;
    }
    /// 暂停或更新的运行已经接管状态时，旧运行不得再写入状态。
    fn set_run_status(&self, generation: u64, status: TaskStatus) -> bool {
        let mut state = self.status.lock().unwrap();
        if state.generation != generation || state.status == TaskStatus::Paused {
            return false;
        }
        state.status = status;
        true
    }
    fn total(&self) -> Option<u64> {
        let t = self.total.load(Ordering::Relaxed);
        (t > 0).then_some(t)
    }
    fn speed(&self) -> f64 {
        f64::from_bits(self.speed.load(Ordering::Relaxed))
    }
    fn set_speed(&self, v: f64) {
        self.speed.store(v.to_bits(), Ordering::Relaxed);
    }
    fn dir(&self) -> PathBuf {
        self.dir.lock().unwrap().clone()
    }
    fn path(&self) -> PathBuf {
        self.dir.lock().unwrap().join(&*self.file_name.lock().unwrap())
    }
    /// 下载数据实际写入的文件
    fn write_path(&self) -> PathBuf {
        let path = self.path();
        if self.part_file.load(Ordering::Relaxed) { part_path(&path) } else { path }
    }
    fn push_history(&self, bps: f64) {
        let mut h = self.history.lock().unwrap();
        if h.len() == SPEED_HISTORY_LEN {
            h.pop_front();
        }
        h.push_back(bps);
    }
}

fn unix_secs(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn from_unix(secs: i64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs.max(0) as u64)
}

impl Engine {
    pub fn new(handle: Handle, config: Config) -> Self {
        Self::build(handle, config, None)
    }

    /// 带持久化的引擎；之后调用 [`Engine::load`] 恢复历史任务。
    pub fn with_store(handle: Handle, config: Config, store: Arc<Store>) -> Self {
        Self::build(handle, config, Some(store))
    }

    fn build(handle: Handle, config: Config, store: Option<Arc<Store>>) -> Self {
        Self::with_queue_clock(handle, config, store, Arc::new(SystemQueueClock))
    }

    /// 可注入调度时钟；生产调用通常使用 new/with_store。
    pub fn with_queue_clock(
        handle: Handle,
        mut config: Config,
        store: Option<Arc<Store>>,
        queue_clock: Arc<dyn QueueClock>,
    ) -> Self {
        config.connections = config.connections.clamp(1, MAX_CONNECTIONS);
        let network = NetworkRuntime::new(
            NetworkPolicy {
                connect_timeout_secs: config.connect_timeout.as_secs().clamp(1, 86400),
                retries: config.retries.min(100),
                ..NetworkPolicy::default()
            },
            &config.user_agent,
        )
        .expect("构建 HTTP client 失败");
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        let records = store
            .as_ref()
            .map(|s| s.load_queues())
            .transpose()
            .unwrap_or_else(|e| {
                tracing::error!("读取队列失败，等待 load 返回错误: {e}");
                None
            })
            .unwrap_or_else(|| vec![QueueRecord::main()]);
        let quota = Quota::new(store.clone(), queue_clock.clone());
        let conflict_policy = store
            .as_ref()
            .and_then(|store| store.get_setting("file_conflict_policy").ok().flatten())
            .as_deref()
            .and_then(FileConflictPolicy::parse)
            .unwrap_or_default();
        let mark_of_the_web = store
            .as_ref()
            .and_then(|store| store.get_setting(MARK_OF_THE_WEB_KEY).ok().flatten())
            .is_none_or(|value| value != "0");
        let ftp_defaults = store
            .as_ref()
            .and_then(|store| store.get_setting("ftp_defaults").ok().flatten())
            .and_then(|value| serde_json::from_str::<FtpTaskOptions>(&value).ok())
            .filter(|options| options.username.is_none() && options.validate("ftp://localhost/default").is_ok())
            .unwrap_or_default();
        let inner = Arc::new(Inner {
            handle,
            network: Mutex::new(network),
            file_conflict_policy: Mutex::new(conflict_policy),
            mark_of_the_web: AtomicBool::new(mark_of_the_web),
            ftp_defaults: Mutex::new(ftp_defaults),
            target_registry: crate::TargetRegistry::default(),
            destination_router: Mutex::new(None),
            tasks: Mutex::new(BTreeMap::new()),
            quiescent: AtomicBool::new(false),
            next_id: AtomicU64::new(1),
            events,
            limiter: Arc::new(Limiter::new(config.speed_limit)),
            quota,
            connections: AtomicUsize::new(config.connections),
            config,
            store,
            queues: Mutex::new(records.into_iter().map(|q| (q.id, q)).collect()),
            queue_clock,
            queue_wake: Arc::new(Notify::new()),
            run_slots: Mutex::new(BTreeMap::new()),
        });
        queues::start_loop(&inner);
        Self { inner }
    }

    pub fn store(&self) -> Option<&Arc<Store>> {
        self.inner.store.as_ref()
    }

    pub fn try_quiesce(&self) -> Option<Quiescence> {
        let tasks = self.inner.tasks.lock().unwrap();
        if self.inner.quiescent.load(Ordering::Acquire)
            || !self.inner.run_slots.lock().unwrap().is_empty()
            || tasks.values().any(|entry| {
                entry.running || entry.shared.status().is_active() || entry.shared.status() == TaskStatus::FileConflict
            })
        {
            return None;
        }
        self.inner.quiescent.store(true, Ordering::Release);
        Some(Quiescence { inner: self.inner.clone(), committed: false })
    }

    // Call with tasks locked to serialize against try_quiesce and queue dispatch.
    fn require_admission(&self) -> Result<()> {
        if self.inner.quiescent.load(Ordering::Acquire) {
            Err(Error::InvalidTaskUpdate("应用正在准备退出，暂不接受新的下载操作".into()))
        } else {
            Ok(())
        }
    }

    /// 从数据库恢复任务。`auto_resume` 为 true 时，上次活动的任务回到各自队列等待调度；否则恢复为已暂停，
    /// 但停止或等待定时启动的队列里的等待任务保持等待，队列开始时照常启动。
    /// 仅允许在尚未添加或恢复任务时调用，避免替换正在运行的任务及其文件锁。返回恢复的任务数。
    pub fn load(&self, auto_resume: bool) -> Result<usize> {
        let Some(store) = &self.inner.store else {
            return Ok(0);
        };
        let mut tasks = self.inner.tasks.lock().unwrap();
        let mut queues = self.inner.queues.lock().unwrap();
        if !tasks.is_empty() || !self.inner.run_slots.lock().unwrap().is_empty() {
            return Err(Error::Internal("恢复历史任务必须在添加或运行任务之前进行".into()));
        }
        self.load_site_auth()?;
        // 与调度器串行读取，避免读取过程中定时边界被消费、然后又被旧快照覆盖。
        let records = store.load_tasks()?;
        let loaded_queues = store.load_queues()?;
        let mut count = 0;
        *queues = loaded_queues.into_iter().map(|q| (q.id, q)).collect();
        // 停止（含等待定时启动）的队列里，活动状态只表示“等队列开始”，上次退出时并没有在下载。
        let waiting_for_queue: std::collections::BTreeSet<TaskId> =
            queues.values().filter(|q| !q.running).flat_map(|q| q.task_ids.iter().copied()).collect();
        for rec in records {
            let Ok(url) = parse_download_url(&rec.url) else {
                tracing::warn!(id = rec.id.0, "跳过无效 URL 的任务");
                continue;
            };
            let header_map = build_headers(&rec.headers).unwrap_or_else(|e| {
                tracing::warn!(id = rec.id.0, "忽略无效的请求头: {e}");
                HeaderMap::new()
            });
            // 一条无法通过校验的 FTP 记录只影响它自己：保留在列表里并标记失败，其余历史照常恢复。
            let mut invalid_ftp = None;
            let ftp_options = if is_ftp(&url) {
                let options = match rec.ftp_options {
                    Some(options) => options,
                    None => FtpTaskOptions::for_url(url.as_str()).unwrap_or_else(|error| {
                        invalid_ftp = Some(error.to_string());
                        FtpTaskOptions::default()
                    }),
                };
                if invalid_ftp.is_none()
                    && let Err(error) = options.validate(url.as_str())
                {
                    invalid_ftp = Some(error.to_string());
                }
                Some(options)
            } else {
                None
            };
            if let Some(error) = &invalid_ftp {
                tracing::warn!(id = rec.id.0, "FTP 任务配置无效: {error}");
            }
            let status = match (rec.status, invalid_ftp) {
                (TaskStatus::Completed, _) => TaskStatus::Completed,
                (_, Some(error)) => TaskStatus::Failed(format!("FTP 任务配置无效: {error}")),
                _ if ftp_options.as_ref().is_some_and(|opts| opts.username.is_some()) => {
                    TaskStatus::Failed(Error::FtpAuthenticationRequired.to_string())
                }
                (TaskStatus::FileConflict, _) => TaskStatus::FileConflict,
                (TaskStatus::Failed(e), _) => TaskStatus::Failed(e),
                (status, _) if status.is_active() && (auto_resume || waiting_for_queue.contains(&rec.id)) => {
                    TaskStatus::Queued
                }
                _ => TaskStatus::Paused,
            };
            let mut segments = rec.segments;
            segments.reset_active();
            let downloaded = if status == TaskStatus::Completed {
                rec.total.unwrap_or(rec.downloaded)
            } else {
                segments.total_downloaded()
            };
            let shared = Arc::new(TaskShared {
                id: rec.id,
                url,
                headers: rec.headers,
                browser_source: Mutex::new(rec.browser_source),
                header_map,
                description: Mutex::new(rec.description),
                sha256: Mutex::new(rec.sha256),
                limiter: Arc::new(Limiter::new(rec.speed_limit)),
                source_changed: AtomicBool::new(rec.source_changed),
                sync_state: Mutex::new(rec.sync_state),
                sync_probe: Mutex::new(None),
                prefetched_probe: Mutex::new(None),
                ftp_options: Mutex::new(ftp_options),
                ftp_credentials: Mutex::new(None),
                conflict_resolution: Mutex::new(None),
                conflict_target: Mutex::new(if status == TaskStatus::FileConflict {
                    crate::platform::FileStamp::of_path(&rec.dir.join(&rec.file_name)).ok()
                } else {
                    None
                }),
                dir: Mutex::new(rec.dir),
                route_base: Mutex::new(rec.route_base),
                file_name: Mutex::new(rec.file_name),
                part_file: AtomicBool::new(rec.part_file),
                discard: AtomicBool::new(false),
                user_named: rec.user_named,
                status: Mutex::new(RunStatus { status, generation: 0 }),
                run_lock: tokio::sync::Mutex::new(()),
                total: AtomicU64::new(rec.total.unwrap_or(0)),
                downloaded: AtomicU64::new(downloaded),
                speed: AtomicU64::new(0),
                resumable: AtomicBool::new(rec.resumable),
                etag: Mutex::new(rec.etag),
                entity: Mutex::default(),
                entity_changed: AtomicBool::new(false),
                weak_validators: AtomicU8::new(WEAK_TRUSTED),
                segments: Mutex::new(segments),
                created_at: from_unix(rec.created_at),
                completed_at: Mutex::new(rec.completed_at.map(from_unix)),
                history: Mutex::default(),
            });
            tasks.insert(
                rec.id,
                Entry {
                    shared,
                    cancel: CancellationToken::new(),
                    running: false,
                    run_queue: None,
                    connections: self.connections(),
                },
            );
            self.inner.next_id.fetch_max(rec.id.0 + 1, Ordering::Relaxed);
            count += 1;
        }
        drop(queues);
        drop(tasks);
        self.inner.queue_wake.notify_one();
        Ok(count)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.inner.events.subscribe()
    }

    /// 设置按响应选保存目录的路由，只作用于带 [`AddOptions::route_base`] 且尚未开始下载的任务。
    /// 没有路由时这些任务留在添加时的暂定目录。
    pub fn set_destination_router(&self, router: Option<DestinationRouter>) {
        *self.inner.destination_router.lock().unwrap() = router;
    }

    /// 启动时的配置；当前默认连接数请用 [`Self::connections`] 读取。
    pub fn config(&self) -> &Config {
        &self.inner.config
    }

    /// 新建任务或下次继续任务时使用的最大连接数。
    pub fn connections(&self) -> usize {
        self.inner.connections.load(Ordering::Relaxed)
    }

    /// 更新默认连接数，限于 1..=MAX_CONNECTIONS；已经运行的任务不受影响。
    pub fn set_connections(&self, connections: usize) {
        self.inner.connections.store(connections.clamp(1, MAX_CONNECTIONS), Ordering::Relaxed);
    }

    pub fn quota(&self) -> QuotaSnapshot {
        self.inner.quota.snapshot()
    }

    /// 配额变更保留当前窗口用量，并立即唤醒等待中的下载；窗口和账本自动持久化。
    pub fn set_quota_policy(&self, policy: QuotaPolicy) -> Result<()> {
        self.inner.quota.set_policy(policy)
    }

    pub fn network_policy(&self) -> NetworkPolicy {
        self.inner.network.lock().unwrap().policy.clone()
    }

    /// 先验证并构建客户端，再原子替换默认策略；活动 run 保留原客户端和参数。
    pub fn set_network_policy(&self, policy: NetworkPolicy) -> Result<()> {
        let mut network = NetworkRuntime::new(policy, &self.inner.config.user_agent)?;
        let mut current = self.inner.network.lock().unwrap();
        network.inherit_auth(&current);
        *current = network;
        Ok(())
    }

    pub fn speed_limit(&self) -> u64 {
        self.inner.limiter.rate()
    }

    pub fn file_conflict_policy(&self) -> FileConflictPolicy {
        *self.inner.file_conflict_policy.lock().unwrap()
    }

    pub fn target_registry(&self) -> crate::TargetRegistry {
        self.inner.target_registry.clone()
    }

    pub fn set_file_conflict_policy(&self, policy: FileConflictPolicy) -> Result<()> {
        let mut current = self.inner.file_conflict_policy.lock().unwrap();
        if let Some(store) = &self.inner.store {
            store.set_setting("file_conflict_policy", policy.as_str())?;
        }
        *current = policy;
        Ok(())
    }

    /// 下载完成的文件是否写上“来自互联网”标记（Windows 的 `Zone.Identifier`），默认开启。
    /// 其它系统没有对应机制，这个选项不起作用。
    pub fn mark_of_the_web(&self) -> bool {
        self.inner.mark_of_the_web.load(Ordering::Relaxed)
    }

    /// 持久化后对之后完成的下载生效；已经下载好的文件不受影响。
    pub fn set_mark_of_the_web(&self, enabled: bool) -> Result<()> {
        if let Some(store) = &self.inner.store {
            store.set_setting(MARK_OF_THE_WEB_KEY, if enabled { "1" } else { "0" })?;
        }
        self.inner.mark_of_the_web.store(enabled, Ordering::Relaxed);
        Ok(())
    }

    /// 单次处理等待确认的任务；覆盖授权只作用于当时展示的目标，不改变全局策略。
    pub fn resolve_file_conflict(&self, id: TaskId, policy: FileConflictPolicy) -> Result<()> {
        if policy == FileConflictPolicy::Ask {
            return Err(Error::InvalidTaskUpdate("请选择覆盖、重命名或跳过".into()));
        }
        let tasks = self.inner.tasks.lock().unwrap();
        self.require_admission()?;
        let entry = tasks.get(&id).ok_or(Error::TaskNotFound)?;
        if entry.shared.status() != TaskStatus::FileConflict {
            return Err(Error::InvalidTaskUpdate("任务当前没有等待处理的同名文件".into()));
        }
        if policy == FileConflictPolicy::Overwrite && self.inner.target_registry.is_reserved(&entry.shared.path())? {
            return Err(Error::InvalidTaskUpdate("同名文件正由另一个任务使用，请重命名或稍后重试".into()));
        }
        if policy == FileConflictPolicy::Overwrite {
            sync::check_unfinished_owner(&tasks, &entry.shared, &entry.shared.path())?;
        }
        let mut record = record_of(&entry.shared);
        record.status = if policy == FileConflictPolicy::Skip { TaskStatus::Paused } else { TaskStatus::Queued };
        if let Some(store) = &self.inner.store {
            store.save_task(&record)?;
        }
        if policy == FileConflictPolicy::Skip {
            entry.shared.mark_paused();
            entry.cancel.cancel();
        } else {
            *entry.shared.conflict_resolution.lock().unwrap() = Some(policy);
            entry.shared.queue_again();
        }
        let _ = self.inner.events.send(Event::Changed(id));
        drop(tasks);
        self.inner.queue_wake.notify_one();
        Ok(())
    }

    pub fn set_speed_limit(&self, bps: u64) {
        self.inner.limiter.set_rate(bps);
    }

    pub fn add(&self, opts: AddOptions) -> Result<TaskId> {
        self.enqueue(opts, MAIN_QUEUE_ID)
    }

    /// 加入指定队列末尾；队列停止或达到并发上限时保持等待。
    pub fn enqueue(&self, opts: AddOptions, queue: QueueId) -> Result<TaskId> {
        let url = parse_download_url(&opts.url)?;
        let ftp = is_ftp(&url).then(|| self.ftp_options_for_url(&url)).transpose()?;
        self.enqueue_transport(opts, queue, ftp, None, None, BrowserDownload::default())
    }

    /// 同 [`Engine::add`]，但带上刚用 [`Engine::probe_url`] 拿到的探测结果，
    /// 任务首次开始时（短时间内）复用它而不再探测一次。
    pub fn add_probed(&self, opts: AddOptions, probe: ProbeInfo) -> Result<TaskId> {
        self.enqueue_probed(opts, MAIN_QUEUE_ID, probe)
    }

    /// 同 [`Engine::add_probed`]，但加入指定队列（询问模式下用户在对话框里选的队列）。
    pub fn enqueue_probed(&self, opts: AddOptions, queue: QueueId, probe: ProbeInfo) -> Result<TaskId> {
        self.enqueue_browser_download(opts, queue, BrowserDownload::default(), Some(probe))
    }

    /// 浏览器提供的文件信息用来识别失效任务；只有刚取得的探测结果才能用于实际下载。
    pub fn enqueue_browser_download(
        &self,
        opts: AddOptions,
        queue: QueueId,
        mut source: BrowserDownload,
        probe: Option<ProbeInfo>,
    ) -> Result<TaskId> {
        let url = parse_download_url(&opts.url)?;
        if is_ftp(&url) {
            return self.enqueue(opts, queue);
        }
        source.source_page = source.source_page.as_deref().and_then(|page| refresh_page(page, false));
        if let Some(info) = &probe {
            source.file_name.get_or_insert_with(|| info.file_name.clone());
            source.size = info.size.or(source.size);
        }
        self.enqueue_transport(opts, queue, None, None, probe.map(|info| (Instant::now(), info)), source)
    }

    /// FTP/FTPS 与普通下载共用队列。凭据只在本次会话内保留。
    pub fn enqueue_ftp(
        &self,
        mut opts: AddOptions,
        queue: QueueId,
        mut ftp: FtpTaskOptions,
        credentials: Option<FtpCredentials>,
    ) -> Result<TaskId> {
        if let Some(credentials) = &credentials {
            if ftp.username.as_deref().is_some_and(|username| username != credentials.username()) {
                return Err(Error::InvalidTaskUpdate("FTP 凭据用户名与任务配置不符".into()));
            }
            ftp.username = Some(credentials.username().to_owned());
        }
        ftp.validate(&opts.url)?;
        ftp.check_ca()?;
        if ftp.tls == crate::FtpTlsMode::Implicit {
            // 隐式 TLS 的地址统一记为 ftps://：URL 解析会丢掉 ftp:// 上写明的 :21，
            // 之后就无法与隐式默认端口 990 区分。
            opts.url = swoop_ftp::FtpRequest::new(&opts.url)?.with_tls(ftp.tls)?.connection_url();
        }
        self.enqueue_transport(opts, queue, Some(ftp), credentials, None, BrowserDownload::default())
    }

    fn enqueue_transport(
        &self,
        opts: AddOptions,
        queue: QueueId,
        mut ftp_options: Option<FtpTaskOptions>,
        ftp_credentials: Option<FtpCredentials>,
        prefetched_probe: Option<(Instant, ProbeInfo)>,
        browser_source: BrowserDownload,
    ) -> Result<TaskId> {
        let url = parse_download_url(&opts.url)?;
        if let Some(ftp) = &mut ftp_options {
            // 所有添加入口都经过这里；下面存的是规范化地址，写明的 :21 只能在此记下。
            ftp.default_port_written = ftp::default_port_written(&opts.url);
        }
        if is_ftp(&url) && !opts.headers.is_empty() {
            return Err(Error::InvalidTaskUpdate("FTP 认证必须使用独立凭据，不能设置 HTTP 请求头".into()));
        }
        let header_map = build_headers(&opts.headers)?;
        let created_at = SystemTime::now();
        let user_named = opts.file_name.is_some();
        if let Some(name) = &opts.file_name
            && (name.contains(['/', '\\']) || name.trim_matches(|c: char| c == '.' || c.is_whitespace()).is_empty())
        {
            return Err(Error::InvalidTaskUpdate("文件名必须是单个非空名称，不能包含路径".into()));
        }
        let file_name = opts.file_name.map(|name| sanitize_file_name(&name)).unwrap_or_default();
        // 名字是调用方定的，目录也就按它定好了，不再按响应改。
        let route_base = opts.route_base.filter(|_| !user_named);
        let sha256 = crate::util::normalize_sha256(opts.sha256.as_deref())?;
        let mut tasks = self.inner.tasks.lock().unwrap();
        self.require_admission()?;
        let mut queues = self.inner.queues.lock().unwrap();
        let queue_record = queues.get_mut(&queue).ok_or(Error::QueueNotFound)?;

        let id = match &self.inner.store {
            Some(store) => store.insert_task_in_queue(
                &TaskRecord {
                    id: TaskId(0),
                    url: url.to_string(),
                    dir: opts.dir.clone(),
                    file_name: file_name.clone(),
                    user_named,
                    total: None,
                    resumable: false,
                    etag: None,
                    status: TaskStatus::Queued,
                    segments: SegmentMap::default(),
                    downloaded: 0,
                    created_at: unix_secs(created_at),
                    completed_at: None,
                    headers: opts.headers.clone(),
                    browser_source: browser_source.clone(),
                    description: String::new(),
                    sha256: sha256.clone(),
                    speed_limit: 0,
                    source_changed: false,
                    sync_state: Default::default(),
                    ftp_options: ftp_options.clone(),
                    part_file: false,
                    route_base: route_base.clone(),
                },
                queue,
            )?,
            None => TaskId(self.inner.next_id.fetch_add(1, Ordering::Relaxed)),
        };

        let shared = Arc::new(TaskShared {
            id,
            url,
            headers: opts.headers,
            browser_source: Mutex::new(browser_source),
            header_map,
            description: Mutex::new(String::new()),
            sha256: Mutex::new(sha256),
            limiter: Arc::new(Limiter::new(0)),
            source_changed: AtomicBool::new(false),
            sync_state: Mutex::default(),
            sync_probe: Mutex::new(None),
            prefetched_probe: Mutex::new(prefetched_probe),
            ftp_options: Mutex::new(ftp_options),
            ftp_credentials: Mutex::new(ftp_credentials),
            conflict_resolution: Mutex::new(None),
            conflict_target: Mutex::new(None),
            dir: Mutex::new(opts.dir),
            route_base: Mutex::new(route_base),
            user_named,
            file_name: Mutex::new(file_name),
            part_file: AtomicBool::new(false),
            discard: AtomicBool::new(false),
            status: Mutex::new(RunStatus { status: TaskStatus::Queued, generation: 0 }),
            run_lock: tokio::sync::Mutex::new(()),
            total: AtomicU64::new(0),
            downloaded: AtomicU64::new(0),
            speed: AtomicU64::new(0),
            resumable: AtomicBool::new(false),
            etag: Mutex::new(None),
            entity: Mutex::default(),
            entity_changed: AtomicBool::new(false),
            weak_validators: AtomicU8::new(WEAK_TRUSTED),
            segments: Mutex::new(SegmentMap::default()),
            created_at,
            completed_at: Mutex::new(None),
            history: Mutex::default(),
        });
        let cancel = CancellationToken::new();
        tasks.insert(id, Entry { shared, cancel, running: false, run_queue: None, connections: self.connections() });
        queue_record.task_ids.push(id);
        drop(queues);
        drop(tasks);
        self.inner.queue_wake.notify_one();
        Ok(id)
    }

    /// 不建任务，只探测一次（文件名、大小、是否可续传）。供浏览器桥接在接管下载前确认链接可用。
    pub async fn probe_url(&self, url: &str, headers: &[(String, String)]) -> Result<ProbeInfo> {
        let port_written = ftp::default_port_written(url);
        let url = parse_download_url(url)?;
        let mut network = self.inner.network.lock().unwrap().clone();
        if is_ftp(&url) {
            if !headers.is_empty() {
                return Err(Error::InvalidTaskUpdate("FTP 不接受 HTTP 请求头".into()));
            }
            let mut options = self.ftp_options_for_url(&url)?;
            options.default_port_written = port_written;
            let ftp = ftp::Runtime::new(&url, &options, None, &network).await?;
            ftp.probe_with_retry(&network.policy, &CancellationToken::new()).await
        } else {
            network.refresh_system_proxy()?;
            probe_with_retry(&network, &url, &build_headers(headers)?, &CancellationToken::new()).await
        }
    }

    pub fn pause(&self, id: TaskId) -> Result<()> {
        let shared = {
            let tasks = self.inner.tasks.lock().unwrap();
            let entry = tasks.get(&id).ok_or(Error::TaskNotFound)?;
            if !entry.shared.mark_paused() {
                return Ok(());
            }
            entry.shared.set_speed(0.0);
            entry.cancel.cancel();
            entry.shared.clone()
        };
        persist(&self.inner, &shared);
        let _ = self.inner.events.send(Event::Changed(id));
        self.inner.queue_wake.notify_one();
        Ok(())
    }

    pub fn resume(&self, id: TaskId) -> Result<()> {
        let mut tasks = self.inner.tasks.lock().unwrap();
        self.require_admission()?;
        let mut queues = self.inner.queues.lock().unwrap();
        let entry = tasks.get_mut(&id).ok_or(Error::TaskNotFound)?;
        if matches!(entry.shared.status(), TaskStatus::Paused | TaskStatus::Failed(_)) {
            if !queues.values().any(|q| q.task_ids.contains(&id)) {
                let mut updated = queues.clone();
                updated.get_mut(&MAIN_QUEUE_ID).ok_or(Error::QueueNotFound)?.task_ids.push(id);
                queues::persist_queues(&self.inner, &updated)?;
                *queues = updated;
            }
            entry.connections = self.connections();
            entry.shared.queue_again();
            persist(&self.inner, &entry.shared);
            self.inner.queue_wake.notify_one();
        }
        Ok(())
    }

    pub fn pause_all(&self) {
        let ids: Vec<TaskId> = self.inner.tasks.lock().unwrap().keys().copied().collect();
        for id in ids {
            let _ = self.pause(id);
        }
    }

    pub fn resume_all(&self) {
        let ids: Vec<TaskId> = self.inner.tasks.lock().unwrap().keys().copied().collect();
        for id in ids {
            let _ = self.resume(id);
        }
    }

    pub fn remove(&self, id: TaskId, delete_file: bool) -> Result<()> {
        let mut tasks = self.inner.tasks.lock().unwrap();
        let mut queues = self.inner.queues.lock().unwrap();
        let entry = tasks.get(&id).ok_or(Error::TaskNotFound)?;
        if let Some(recovery) = &entry.shared.sync_state.lock().unwrap().recovery_path {
            match std::fs::symlink_metadata(recovery) {
                Ok(_) => {
                    return Err(Error::InvalidTaskUpdate(format!(
                        "发布恢复文件仍存在，请先恢复任务再移除：{}",
                        recovery.display()
                    )));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        // 数据库事务失败时，不取消任务、不移除成员，保持 UI、运行状态和数据库一致。
        if let Some(store) = &self.inner.store {
            store.delete_task(id)?;
        }
        let entry = tasks.remove(&id).ok_or(Error::TaskNotFound)?;
        for queue in queues.values_mut() {
            queue.task_ids.retain(|member| *member != id);
        }
        drop(queues);
        drop(tasks);
        entry.shared.discard.store(delete_file, Ordering::Relaxed);
        entry.cancel.cancel();
        self.inner.queue_wake.notify_one();
        // 等待同名处理的任务尚未拥有目标；覆盖下载的区段属于临时文件，
        // 发布成功之前也不能据此删除目标上的用户原件。
        let (publication_unresolved, published) = {
            let state = entry.shared.sync_state.lock().unwrap();
            (state.overwrite || state.recovery_path.is_some(), state.baseline.is_some())
        };
        let status = entry.shared.status();
        // 已发布并留有完成指纹的目标是用户的成品：同步排队、进行、暂停或失败期间，写入路径仍指向它，
        // 但此时的“删除已下载部分”只针对同步自己的暂存文件（由运行退出时清理），不能删成品。
        // 只有任务处于已完成状态时的显式删除才作用于成品文件。
        let published_target_kept = published && status != TaskStatus::Completed;
        // `.swoop` 临时文件只由本任务以 create_new 创建，任何状态下都归它所有。
        let owns_target = entry.shared.part_file.load(Ordering::Relaxed)
            || (status != TaskStatus::FileConflict
                && !publication_unresolved
                && !published_target_kept
                && !entry.shared.segments.lock().unwrap().segments.is_empty());
        if delete_file && owns_target {
            // 运行中的 worker 仍持有句柄：Unix 照常删除，Windows 的 std 句柄允许共享删除。
            let path = entry.shared.write_path();
            if path.is_file() {
                let _ = std::fs::remove_file(path);
            }
        }
        let _ = self.inner.events.send(Event::Removed(id));
        Ok(())
    }

    pub fn task_properties(&self, id: TaskId) -> Result<TaskProperties> {
        let tasks = self.inner.tasks.lock().unwrap();
        let entry = tasks.get(&id).ok_or(Error::TaskNotFound)?;
        Ok(TaskProperties {
            description: entry.shared.description.lock().unwrap().clone(),
            speed_limit: entry.shared.limiter.rate(),
            sha256: entry.shared.sha256.lock().unwrap().clone(),
        })
    }

    /// 描述和任务限速独立落盘；运行中的下载也立即采用新的任务限速。
    pub fn set_task_properties(&self, id: TaskId, properties: TaskProperties) -> Result<()> {
        if properties.description.chars().count() > 4096 || properties.speed_limit > i64::MAX as u64 {
            return Err(Error::InvalidTaskUpdate("描述不得超过 4096 字，限速数值超出范围".into()));
        }
        let sha256 = crate::util::normalize_sha256(properties.sha256.as_deref())?;
        let tasks = self.inner.tasks.lock().unwrap();
        let entry = tasks.get(&id).ok_or(Error::TaskNotFound)?;
        if let Some(store) = &self.inner.store {
            store.save_task_properties(id, &properties.description, properties.speed_limit, sha256.as_deref())?;
        }
        *entry.shared.description.lock().unwrap() = properties.description;
        *entry.shared.sha256.lock().unwrap() = sha256;
        entry.shared.limiter.set_rate(properties.speed_limit);
        let _ = self.inner.events.send(Event::Changed(id));
        Ok(())
    }

    /// 仅等待或暂停/失败且旧运行完全退出的任务可换地址。改变 URL 默认移除所有旧请求头。
    /// 已有片段需在下次探测时通过强 ETag + 已知文件大小核验，否则从零开始。
    pub fn update_task_url(&self, id: TaskId, url: &str, headers: Option<Vec<(String, String)>>) -> Result<()> {
        self.change_task_url(id, url, headers, None)
    }

    pub fn link_refresh_target(&self, id: TaskId) -> Option<LinkRefreshTarget> {
        let tasks = self.inner.tasks.lock().unwrap();
        link_refresh_target(&tasks.get(&id)?.shared)
    }

    /// 在同一任务锁内检查用户确认的失败版本、替换全部请求头并重新排队。
    pub fn refresh_task_url(
        &self,
        target: &LinkRefreshTarget,
        url: &str,
        headers: Vec<(String, String)>,
    ) -> Result<()> {
        self.change_task_url(target.id, url, Some(headers), Some(target))
    }

    fn change_task_url(
        &self,
        id: TaskId,
        url: &str,
        headers: Option<Vec<(String, String)>>,
        refresh: Option<&LinkRefreshTarget>,
    ) -> Result<()> {
        let port_written = ftp::default_port_written(url);
        let url = parse_download_url(url)?;
        let mut tasks = self.inner.tasks.lock().unwrap();
        let entry = tasks.get_mut(&id).ok_or(Error::TaskNotFound)?;
        let state = entry.shared.status.lock().unwrap();
        let generation = state.generation + 1;
        let mut status = state.status.clone();
        drop(state);
        if entry.running || !matches!(status, TaskStatus::Queued | TaskStatus::Paused | TaskStatus::Failed(_)) {
            return Err(Error::InvalidTaskUpdate("请先暂停任务并等待运行结束，再修改地址".into()));
        }
        if let Some(target) = refresh {
            self.require_admission()?;
            if is_ftp(&url) || link_refresh_target(&entry.shared).as_ref() != Some(target) {
                return Err(Error::InvalidTaskUpdate("下载任务已变化，请重新选择刷新地址".into()));
            }
            status = TaskStatus::Queued;
        }
        let changed = entry.shared.url != url;
        let headers = headers.unwrap_or_else(|| if changed { Vec::new() } else { entry.shared.headers.clone() });
        if is_ftp(&url) && !headers.is_empty() {
            return Err(Error::InvalidTaskUpdate("FTP 不接受 HTTP 请求头".into()));
        }
        let header_map = build_headers(&headers)?;
        let mut rec = record_of(&entry.shared);
        rec.url = url.to_string();
        rec.headers = headers.clone();
        rec.ftp_options = if is_ftp(&url) {
            let mut options = match rec.ftp_options {
                Some(options) => options,
                // 原为 HTTP 任务：与新建 FTP 任务一样采用已保存的 FTP 默认配置。
                None => self.ftp_defaults(),
            };
            if url.scheme() == "ftps" {
                options.tls = crate::FtpTlsMode::Implicit;
            } else if entry.shared.url.scheme() == "ftps" && options.tls == crate::FtpTlsMode::Implicit {
                // 隐式 TLS 来自旧的 ftps:// 地址；改回 ftp:// 即回到明文 21 端口。
                options.tls = crate::FtpTlsMode::Plain;
            }
            // 界面回填的是规范化地址：原样保存时沿用此前记下的端口写法。
            options.default_port_written = port_written || (!changed && options.default_port_written);
            options.validate(url.as_str())?;
            Some(options)
        } else {
            None
        };
        let credentials = if changed { None } else { entry.shared.ftp_credentials.lock().unwrap().clone() };
        // 即使 URL 未变，新的认证/协商头也可能选择另一份实体。
        let request_changed = changed || entry.shared.headers != headers;
        rec.source_changed |= refresh.is_some() || request_changed;
        if let Some(target) = refresh {
            rec.browser_source = BrowserDownload {
                source_page: target.referrer.clone(),
                file_name: Some(target.file_name.clone()),
                size: target.size,
            };
        } else if request_changed {
            rec.browser_source = BrowserDownload::default();
            if status.is_expired_link() {
                status = TaskStatus::Paused;
            }
        }
        rec.status = status.clone();
        if refresh.is_some() {
            let mut queues = self.inner.queues.lock().unwrap();
            let rejoin_main = !queues.values().any(|q| q.task_ids.contains(&id));
            let main = queues.get_mut(&MAIN_QUEUE_ID).ok_or(Error::QueueNotFound)?;
            if let Some(store) = &self.inner.store {
                store.save_refreshed_task(&rec)?;
            }
            if rejoin_main {
                main.task_ids.push(id);
            }
            entry.connections = self.connections();
        } else if let Some(store) = &self.inner.store {
            store.save_task(&rec)?;
        }
        let history = entry.shared.history.lock().unwrap().clone();
        entry.shared = Arc::new(TaskShared {
            id,
            url,
            headers,
            header_map,
            browser_source: Mutex::new(rec.browser_source),
            description: Mutex::new(rec.description),
            sha256: Mutex::new(rec.sha256),
            limiter: entry.shared.limiter.clone(),
            source_changed: AtomicBool::new(rec.source_changed),
            sync_state: Mutex::new(rec.sync_state),
            sync_probe: Mutex::new(None),
            prefetched_probe: Mutex::new(None),
            ftp_options: Mutex::new(rec.ftp_options),
            ftp_credentials: Mutex::new(credentials),
            conflict_resolution: Mutex::new(None),
            conflict_target: Mutex::new(None),
            dir: Mutex::new(rec.dir),
            route_base: Mutex::new(rec.route_base),
            file_name: Mutex::new(rec.file_name),
            part_file: AtomicBool::new(rec.part_file),
            discard: AtomicBool::new(false),
            user_named: rec.user_named,
            status: Mutex::new(RunStatus { status, generation }),
            run_lock: tokio::sync::Mutex::new(()),
            total: AtomicU64::new(rec.total.unwrap_or(0)),
            downloaded: AtomicU64::new(rec.downloaded),
            speed: AtomicU64::new(0),
            resumable: AtomicBool::new(rec.resumable),
            etag: Mutex::new(rec.etag),
            entity: Mutex::default(),
            entity_changed: AtomicBool::new(false),
            weak_validators: AtomicU8::new(WEAK_TRUSTED),
            segments: Mutex::new(rec.segments),
            created_at: from_unix(rec.created_at),
            completed_at: Mutex::new(rec.completed_at.map(from_unix)),
            history: Mutex::new(history),
        });
        let _ = self.inner.events.send(Event::Changed(id));
        if refresh.is_some() {
            self.inner.queue_wake.notify_one();
        }
        Ok(())
    }

    /// 全部任务快照，最新的在前
    pub fn snapshot(&self) -> Vec<TaskSnapshot> {
        let tasks = self.inner.tasks.lock().unwrap();
        tasks.values().rev().map(|e| snapshot_of(&e.shared)).collect()
    }

    pub fn snapshot_one(&self, id: TaskId) -> Option<TaskSnapshot> {
        let tasks = self.inner.tasks.lock().unwrap();
        tasks.get(&id).map(|e| snapshot_of(&e.shared))
    }

    /// 任务最近的每秒吞吐（字节/秒），旧的在前，最多 [`SPEED_HISTORY_LEN`] 个。
    /// 只记录下载中的时段；任务不存在时返回空。
    pub fn speed_history(&self, id: TaskId) -> Vec<f64> {
        let tasks = self.inner.tasks.lock().unwrap();
        tasks.get(&id).map(|e| e.shared.history.lock().unwrap().iter().copied().collect()).unwrap_or_default()
    }

    /// 所有活动任务速度之和（字节/秒）
    pub fn global_speed(&self) -> f64 {
        let tasks = self.inner.tasks.lock().unwrap();
        tasks.values().map(|e| e.shared.speed()).sum()
    }
}

fn refresh_page(value: &str, legacy_referer: bool) -> Option<String> {
    let mut url = Url::parse(value).ok()?;
    if !matches!(url.scheme(), "http" | "https") || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    url.set_fragment(None);
    // 跨站 Referer 经常只剩 origin，无法从中还原实际页面。
    if legacy_referer && url.path() == "/" && url.query().is_none() {
        return None;
    }
    Some(url.into())
}

fn link_refresh_target(shared: &TaskShared) -> Option<LinkRefreshTarget> {
    let state = shared.status.lock().unwrap();
    if is_ftp(&shared.url) || !state.status.is_expired_link() {
        return None;
    }
    let generation = state.generation;
    drop(state);
    let source = shared.browser_source.lock().unwrap();
    let referrer = source
        .source_page
        .clone()
        .or_else(|| refresh_page(shared.header_map.get(header::REFERER)?.to_str().ok()?, true));
    // 旧库只有本地文件名和已下载实体的大小。手动换源后不能再以它们代表新地址。
    let same_source = !shared.source_changed.load(Ordering::Relaxed);
    let file_name = source
        .file_name
        .clone()
        .or_else(|| same_source.then(|| shared.file_name.lock().unwrap().clone()))
        .unwrap_or_default();
    Some(LinkRefreshTarget {
        id: shared.id,
        generation,
        url: shared.url.to_string(),
        file_name,
        size: source.size.or_else(|| shared.total().filter(|_| same_source)),
        referrer,
    })
}

fn is_ftp(url: &Url) -> bool {
    matches!(url.scheme(), "ftp" | "ftps")
}

fn parse_download_url(s: &str) -> Result<Url> {
    let url = Url::parse(s.trim())?;
    if is_ftp(&url) {
        swoop_ftp::FtpRequest::new(s.trim())?;
    } else if !matches!(url.scheme(), "http" | "https") {
        return Err(Error::UnsupportedScheme(url.scheme().to_string()));
    }
    Ok(url)
}

fn snapshot_of(s: &TaskShared) -> TaskSnapshot {
    // 注意：不要在结构体字面量里直接 lock()，临时守卫会活到整个表达式结束，
    // 再调用 path() 去锁同一把锁就会自锁死。先取出来再组装。
    let file_name = s.file_name.lock().unwrap().clone();
    let path = s.dir.lock().unwrap().join(&file_name);
    let completed_at = *s.completed_at.lock().unwrap();
    let map = s.segments.lock().unwrap();
    TaskSnapshot {
        id: s.id,
        url: s.url.to_string(),
        file_name,
        path,
        total: s.total(),
        downloaded: s.downloaded.load(Ordering::Relaxed),
        speed_bps: s.speed(),
        status: s.status(),
        resumable: s.resumable.load(Ordering::Relaxed),
        segments: map
            .segments
            .iter()
            .map(|g| SegmentSnapshot { start: g.start, end: g.end, pos: g.pos, state: g.state })
            .collect(),
        active_connections: map.active_count(),
        created_at: s.created_at,
        completed_at,
        sha256: s.sha256.lock().unwrap().clone(),
    }
}

fn record_of(s: &TaskShared) -> TaskRecord {
    let file_name = s.file_name.lock().unwrap().clone();
    let etag = s.etag.lock().unwrap().clone();
    let completed_at = *s.completed_at.lock().unwrap();
    let segments = s.segments.lock().unwrap().clone();
    TaskRecord {
        id: s.id,
        url: s.url.to_string(),
        dir: s.dir(),
        route_base: s.route_base.lock().unwrap().clone(),
        file_name,
        user_named: s.user_named,
        total: s.total(),
        resumable: s.resumable.load(Ordering::Relaxed),
        etag,
        status: s.status(),
        segments,
        downloaded: s.downloaded.load(Ordering::Relaxed),
        created_at: unix_secs(s.created_at),
        completed_at: completed_at.map(unix_secs),
        headers: s.headers.clone(),
        browser_source: s.browser_source.lock().unwrap().clone(),
        description: s.description.lock().unwrap().clone(),
        sha256: s.sha256.lock().unwrap().clone(),
        speed_limit: s.limiter.rate(),
        source_changed: s.source_changed.load(Ordering::Relaxed),
        sync_state: s.sync_state.lock().unwrap().clone(),
        ftp_options: s.ftp_options.lock().unwrap().clone(),
        part_file: s.part_file.load(Ordering::Relaxed),
    }
}

/// 全量写入一次任务记录（有 store 时）
fn persist(inner: &Inner, shared: &TaskShared) {
    if let Some(store) = &inner.store
        && let Err(e) = store.save_task(&record_of(shared))
    {
        tracing::warn!(task = shared.id.0, "保存任务失败: {e}");
    }
}

async fn probe_with_retry(
    network: &NetworkRuntime,
    url: &Url,
    headers: &HeaderMap,
    cancel: &CancellationToken,
) -> Result<ProbeInfo> {
    let mut attempt = 0;
    loop {
        let result = tokio::select! {
            response = probe_network(network, url, headers) => response,
            _ = cancel.cancelled() => return Err(Error::Cancelled),
        };
        match result {
            Ok(info) => match crate::probe::html_instead_of_file(url, &info) {
                Some(name) => return Err(Error::HtmlInsteadOfFile(name)),
                None => return Ok(info),
            },
            Err(error) if attempt < network.policy.retries && retryable(&error) => {
                attempt += 1;
                wait_retry(&network.policy, attempt, &error, cancel).await?;
            }
            Err(error) => return Err(error),
        }
    }
}

struct RunNetwork {
    network: NetworkRuntime,
    ftp: Option<ftp::Runtime>,
}
impl std::ops::Deref for RunNetwork {
    type Target = NetworkRuntime;
    fn deref(&self) -> &Self::Target {
        &self.network
    }
}
impl RunNetwork {
    async fn for_task(mut network: NetworkRuntime, shared: &TaskShared) -> Result<Self> {
        // 代理账号可能要从系统凭据库异步读取，锁不能跨 await 持有。
        let options = shared.ftp_options.lock().unwrap().clone();
        let ftp = match options {
            Some(options) => {
                let credentials = shared.ftp_credentials.lock().unwrap().clone();
                Some(ftp::Runtime::new(&shared.url, &options, credentials, &network).await?)
            }
            None => {
                network.refresh_system_proxy()?;
                None
            }
        };
        Ok(Self { network, ftp })
    }
}
async fn probe_task(network: &RunNetwork, shared: &TaskShared, cancel: &CancellationToken) -> Result<ProbeInfo> {
    if let Some(ftp) = &network.ftp {
        ftp.probe_with_retry(&network.policy, cancel).await
    } else {
        let prefetched = shared.prefetched_probe.lock().unwrap().take();
        let info = match prefetched {
            Some((at, info)) if at.elapsed() < PREFETCHED_PROBE_TTL => info,
            _ => probe_with_retry(network, &shared.url, &shared.header_map, cancel).await?,
        };
        let mut source = shared.browser_source.lock().unwrap();
        source.file_name.get_or_insert_with(|| info.file_name.clone());
        source.size = info.size.or(source.size);
        Ok(info)
    }
}

/// 复用调用方探测结果的有效期；超时说明任务排了队，链接状态可能已变，重新探测
const PREFETCHED_PROBE_TTL: Duration = Duration::from_secs(30);

fn spawn_run(inner: Arc<Inner>, shared: Arc<TaskShared>, cancel: CancellationToken, connections: usize) {
    let handle = inner.handle.clone();
    let generation = shared.begin_run();
    let network = Arc::new(inner.network.lock().unwrap().clone());
    handle.spawn(async move {
        let _run = shared.run_lock.lock().await;
        let id = shared.id;
        let result = match RunNetwork::for_task(network.as_ref().clone(), &shared).await {
            Ok(network) => sync::run(&inner, &shared, cancel.clone(), connections, generation, Arc::new(network)).await,
            Err(error) => Err(error),
        };
        shared.set_speed(0.0);
        match result {
            Ok(changed) => {
                if shared.set_run_status(generation, TaskStatus::Completed) {
                    {
                        let mut state = shared.sync_state.lock().unwrap();
                        state.pending = false;
                        state.overwrite = false;
                    }
                    if changed {
                        *shared.completed_at.lock().unwrap() = Some(SystemTime::now());
                    }
                    persist(&inner, &shared);
                    let _ = inner.events.send(if changed { Event::Completed(id) } else { Event::Changed(id) });
                }
            }
            Err(Error::FileConflict) => {
                if shared.set_run_status(generation, TaskStatus::FileConflict) {
                    persist(&inner, &shared);
                    let _ = inner.events.send(Event::FileConflict(id));
                }
            }
            Err(Error::FileSkipped) => {
                if shared.set_run_status(generation, TaskStatus::Paused) {
                    persist(&inner, &shared);
                    let _ = inner.events.send(Event::Changed(id));
                }
            }
            Err(e) => {
                // run_lock 保证这里清理的还是旧运行的区段，新运行尚未创建 worker。
                shared.segments.lock().unwrap().reset_active();
                // 校验不符另存的副本位置也写进快照，详情面板据此指出保留文件，重启后仍在。
                let failed = shared.set_run_status(generation, TaskStatus::Failed(e.to_string()));
                persist(&inner, &shared);
                if failed {
                    tracing::warn!(task = id.0, "下载失败: {e}");
                    let _ = inner.events.send(Event::Failed(id, e.to_string()));
                } else {
                    let _ = inner.events.send(Event::Changed(id));
                }
            }
        }
        // 运行期间磁盘上的流量账本是成批预留或定期落盘的，这里对齐到准确用量。
        inner.quota.flush();
        // 下载中被移除：取消前刚创建或仍在写的临时文件，等运行退出、句柄关闭后再删一次。
        if shared.discard.load(Ordering::Relaxed) && shared.part_file.load(Ordering::Relaxed) {
            let _ = std::fs::remove_file(shared.write_path());
        }
        let mut tasks = inner.tasks.lock().unwrap();
        if let Some(entry) = tasks.get_mut(&id) {
            entry.running = false;
            entry.run_queue = None;
        }
        inner.run_slots.lock().unwrap().remove(&id);
        drop(tasks);
        inner.queue_wake.notify_one();
    });
}

struct RunTarget {
    file: Option<File>,
    info: ProbeInfo,
    staging: bool,
}

async fn run_task(
    inner: &Arc<Inner>,
    shared: &Arc<TaskShared>,
    cancel: CancellationToken,
    connections: usize,
    generation: u64,
    network: Arc<RunNetwork>,
    target: RunTarget,
) -> Result<()> {
    let id = shared.id;
    let RunTarget { file: target, mut info, staging: sync_download } = target;
    // 对外部预探测结果也采用相同约束，不能把总长未知的第一个 206 当成完整文件。
    info.resumable &= info.size.is_some();
    // 调用方进入探测时已经发过状态事件，这里只确认运行没有被暂停或接管。
    if !shared.set_run_status(generation, TaskStatus::Probing) {
        return Err(Error::Cancelled);
    }

    tracing::info!(task = id.0, size = ?info.size, resumable = info.resumable, name = %info.file_name, "探测完成");

    // 在修改远端验证器或区段前确认目标。新任务原子占用文件名，已有进度绝不偷偷新建缺失文件。
    let file = match target {
        Some(file) => file,
        None => {
            let dir = shared.dir();
            std::fs::create_dir_all(&dir)?;
            let map = shared.segments.lock().unwrap();
            let name = shared.file_name.lock().unwrap();
            if name.contains(['/', '\\']) {
                return Err(Error::InvalidTaskUpdate("文件名不能包含路径".into()));
            }
            {
                let path = dir.join(&*name);
                let file = if shared.part_file.load(Ordering::Relaxed) {
                    match open_resume_file(&part_path(&path)) {
                        // 改名完成、记录落盘前退出：数据已经在目标文件上。
                        Err(error)
                            if error.kind() == std::io::ErrorKind::NotFound && map.all_done() && path.is_file() =>
                        {
                            shared.part_file.store(false, Ordering::Relaxed);
                            open_resume_file(&path)?
                        }
                        file => file?,
                    }
                } else {
                    open_resume_file(&path)?
                };
                let size = file.metadata()?.len();
                let required =
                    map.segments.iter().filter(|s| s.pos > 0).map(|s| s.start.saturating_add(s.pos)).max().unwrap_or(0);
                // 文件短于已记录的进度说明数据丢了，长于总大小说明不是这份下载，两者都不能续传。
                // 介于两者之间是预分配没做完（磁盘满、文件系统不支持大文件或预分配前退出），
                // 已记录的字节都还在，下面按总大小重新扩容即可。
                if size < required || shared.total().is_some_and(|total| size > total) {
                    return Err(Error::InvalidTaskUpdate("续传文件大小已变化，请重新添加下载".into()));
                }
                file
            }
        }
    };

    // 规划新实体会更新续传字段；写库失败时恢复它们，防止下一次重试将旧片段
    // 误认成新实体，或因失败规划的新大小而拒绝原本仍有效的本地文件。
    let previous = record_of(shared);
    // 上一次运行中途发现远端换了版本：旧片段来自哪个版本已不可信，这一次单连接整体下载。
    let restart_after_change = shared.entity_changed.swap(false, Ordering::Relaxed);
    let connections = if restart_after_change { 1 } else { connections };
    // FTP 没有 ETag：用探测到的 MDTM 作为弱验证器，变化即丢弃旧进度；它不带引号，
    // 因此永远不满足下面换源后的强 ETag 条件。
    let entity_tag = network.ftp.as_ref().map_or_else(|| info.etag.clone(), ftp::Runtime::validator);
    // 暂存区（同步、覆盖）每次运行都完整下载；其余 FTP 任务可在校验后续传。
    let ftp_resume = network.ftp.as_ref().is_some_and(|ftp| ftp.allow_resume(!sync_download));
    // 续传校验：ETag 或大小变了，说明远端文件已更新，丢弃旧进度
    {
        let mut map = shared.segments.lock().unwrap();
        if restart_after_change {
            *map = SegmentMap::default();
        }
        if !map.segments.is_empty() {
            let old_etag = shared.etag.lock().unwrap().clone();
            let etag_changed = matches!((&old_etag, &entity_tag), (Some(a), Some(b)) if a != b);
            let size_changed = info.size.is_some() && shared.total() != info.size;
            let changed_source_unverified = shared.source_changed.load(Ordering::Relaxed)
                && !(info.size.is_some()
                    && shared.total() == info.size
                    && matches!((&old_etag, &entity_tag), (Some(old), Some(new)) if old == new && crate::sync::strong_etag(old)));
            if etag_changed || size_changed || changed_source_unverified {
                tracing::info!(task = id.0, "远端文件已变化，从头下载");
                *map = SegmentMap::default();
            }
        }
    }
    *shared.etag.lock().unwrap() = entity_tag;
    *shared.entity.lock().unwrap() =
        EntityValidators { etag: info.etag.clone(), last_modified: info.last_modified.clone() };
    shared.weak_validators.store(WEAK_TRUSTED, Ordering::Relaxed);
    shared.source_changed.store(false, Ordering::Relaxed);
    shared.total.store(info.size.unwrap_or(0), Ordering::Relaxed);
    // FTP 不走多连接 Range（info.resumable 恒为 false）；对外报告的是这次运行能否用 REST 续传。
    let resumable = match &network.ftp {
        Some(ftp) => ftp_resume && ftp.rest_supported(),
        None => info.resumable,
    };
    shared.resumable.store(resumable, Ordering::Relaxed);

    {
        let mut map = shared.segments.lock().unwrap();
        // FTP 的已有单段留给 ftp::download 做重叠校验后续传，不在这里按 SIZE/MDTM 直接信任。
        if map.segments.is_empty() || !(info.resumable || ftp_resume) {
            // 非 Range 服务器无法从断点继续；每次新运行必须从头重建单段。
            *map = if sync_download || network.ftp.is_some() {
                SegmentMap::single_unknown()
            } else {
                match (info.size, info.resumable) {
                    (Some(size), true) => SegmentMap::plan(size, connections, inner.config.min_segment),
                    (Some(size), false) => SegmentMap::single_known(size),
                    (None, _) => SegmentMap::single_unknown(),
                }
            };
        } else {
            map.reset_active();
        }
        shared.downloaded.store(map.total_downloaded(), Ordering::Relaxed);
    }

    // 文件名、实体信息和初始区段是重启后判断文件归属的依据，不能只记录警告后
    // 继续写入。必须在扩容、截断及启动 worker 之前成功保存这份记录。
    let mut prepared_record = record_of(shared);
    prepared_record.status = TaskStatus::Downloading;
    if let Some(store) = &inner.store
        && let Err(error) = store.save_task(&prepared_record)
    {
        *shared.segments.lock().unwrap() = previous.segments;
        *shared.etag.lock().unwrap() = previous.etag;
        shared.total.store(previous.total.unwrap_or(0), Ordering::Relaxed);
        shared.downloaded.store(previous.downloaded, Ordering::Relaxed);
        shared.resumable.store(previous.resumable, Ordering::Relaxed);
        shared.source_changed.store(previous.source_changed, Ordering::Relaxed);
        shared.entity_changed.store(restart_after_change, Ordering::Relaxed);
        return Err(error);
    }
    if let Some(size) = info.size {
        // 预分配多为稀疏文件，空间不足要到写入中途才暴露；先按剩余字节数检查。
        let remaining = size.saturating_sub(shared.downloaded.load(Ordering::Relaxed));
        if let Ok(available) = fs2::available_space(shared.dir()) {
            crate::util::ensure_space(remaining, available)?;
        }
    }
    if !sync_download
        && let Some(size) = info.size
        && file.metadata()?.len() != size
    {
        // 各连接从自己的区段起点写入；Windows 上先标成稀疏文件，高位写入才不用同步补零前面的空洞。
        // 不支持稀疏文件的卷（FAT32、exFAT）照旧整块预分配。
        let sparse = crate::platform::set_sparse(&file, true);
        if let Err(error) = &sparse {
            tracing::debug!(task = id.0, "无法使用稀疏文件，按普通方式预分配: {error}");
        }
        // 失败原因（磁盘空间不足、FAT32 单文件 4 GB 上限等）原样带给用户；腾出空间后可直接继续。
        file.set_len(size).map_err(|error| {
            std::io::Error::new(error.kind(), format!("无法为下载预留 {size} 字节的磁盘空间: {error}"))
        })?;
    } else if info.size.is_none() && shared.downloaded.load(Ordering::Relaxed) == 0 {
        // 新的未知大小实体可能比旧文件更短，不能在最终结果后残留旧尾部。
        file.set_len(0)?;
    }
    let file = Arc::new(file);

    if !shared.set_run_status(generation, TaskStatus::Downloading) || cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    let _ = inner.events.send(Event::Changed(id));

    let mut workers = if info.resumable && info.size.is_some() { connections } else { 1 };
    let mut range_fallback_used = false;
    let result = loop {
        // 一个 worker 出错只结束这一轮；任务自己的取消令牌留给暂停、移除和队列停止。
        let round = cancel.child_token();
        let mut set = JoinSet::new();
        for _ in 0..workers {
            set.spawn(worker(
                inner.clone(),
                shared.clone(),
                file.clone(),
                round.clone(),
                network.clone(),
                range_fallback_used,
            ));
        }
        let ticker = inner.handle.spawn(speed_ticker(inner.clone(), shared.clone(), round.clone()));

        let mut result = Ok(());
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    if result.is_ok() {
                        result = Err(e);
                    }
                    round.cancel();
                }
                Err(e) => {
                    if result.is_ok() {
                        result = Err(Error::Internal(format!("worker panic: {e}")));
                    }
                    round.cancel();
                }
            }
        }
        ticker.abort();
        // 弱验证器对不上不足以判定远端换了版本（各镜像节点的修改时间、弱 ETag 常常不同）。
        // 丢弃已写的片段，同一次运行里改用单连接从头下载：整份文件来自一个响应，之后断线续传
        // 不再比较弱验证器；强 ETag 和总大小照常校验。
        let weak_restart = matches!(result, Err(Error::RemoteChanged))
            && shared.weak_validators.load(Ordering::Relaxed) == WEAK_MISMATCH
            && !shared.entity_changed.load(Ordering::Relaxed);
        let range_fallback = matches!(result, Err(Error::RangeNotSupported)) && !range_fallback_used;
        if !(weak_restart || range_fallback) || cancel.is_cancelled() {
            break result;
        }
        workers = 1;
        if range_fallback {
            // 403 也可能是链接过期。等完整 GET 通过校验后再丢弃旧片段，失败时仍可换链续传。
            range_fallback_used = true;
            tracing::info!(task = id.0, "服务器未按 Range 返回区段，改用单连接整体下载");
            continue;
        }
        shared.weak_validators.store(WEAK_IGNORED, Ordering::Relaxed);
        tracing::info!(task = id.0, "各区段响应的修改时间或弱 ETag 不一致，改用单连接从头下载");
        reset_to_single(inner, shared)?;
    };

    result?;
    if !shared.segments.lock().unwrap().all_done() {
        return Err(Error::Incomplete);
    }
    if !sync_download {
        // 写满后不再有空洞，交给用户的是普通文件；失败只是留着稀疏属性，不影响内容。
        let _ = crate::platform::set_sparse(&file, false);
    }
    blocking_io(|| file.sync_all())?;
    if let Some(total) = shared.total() {
        shared.downloaded.store(total, Ordering::Relaxed);
    }
    Ok(())
}

fn reset_to_single(inner: &Inner, shared: &TaskShared) -> Result<()> {
    *shared.segments.lock().unwrap() = match shared.total() {
        Some(size) => SegmentMap::single_known(size),
        None => SegmentMap::single_unknown(),
    };
    shared.downloaded.store(0, Ordering::Relaxed);
    if let Some(store) = &inner.store {
        store.save_task(&record_of(shared))?;
    }
    Ok(())
}

async fn worker(
    inner: Arc<Inner>,
    shared: Arc<TaskShared>,
    file: Arc<File>,
    cancel: CancellationToken,
    network: Arc<RunNetwork>,
    restart_full: bool,
) -> Result<()> {
    loop {
        let idx = if restart_full {
            0
        } else {
            let Some(idx) = shared.segments.lock().unwrap().next_work() else { return Ok(()) };
            idx
        };

        let mut attempt = 0u32;
        loop {
            match download_segment(&inner, &shared, &file, idx, &cancel, &network, restart_full).await {
                Ok(()) if restart_full => return Ok(()),
                Ok(()) => break,
                Err(_) if cancel.is_cancelled() => return Err(Error::Cancelled),
                Err(Error::RangeNotSupported) => return Err(Error::RangeNotSupported),
                Err(e) => {
                    attempt += 1;
                    if attempt > network.policy.retries || !retryable(&e) {
                        return Err(e);
                    }
                    let backoff = crate::network::retry_wait(&network.policy, attempt, &e);
                    tracing::debug!(task = shared.id.0, segment = idx, attempt, "区段出错，{backoff:?} 后重试: {e}");
                    wait_retry(&network.policy, attempt, &e, &cancel).await?;
                }
            }
        }
    }
}

async fn download_segment(
    inner: &Inner,
    shared: &TaskShared,
    file: &File,
    idx: usize,
    cancel: &CancellationToken,
    network: &RunNetwork,
    restart_full: bool,
) -> Result<()> {
    if let Some(ftp) = &network.ftp {
        return ftp::download(inner, shared, file, idx, cancel, ftp).await;
    }
    let resumable = !restart_full && shared.resumable.load(Ordering::Relaxed);
    let (start, end) = if restart_full {
        (0, shared.total().unwrap_or(u64::MAX))
    } else {
        let mut map = shared.segments.lock().unwrap();
        let s = &mut map.segments[idx];
        if !resumable && s.pos > 0 {
            // 非 Range 重试得到的是完整响应，不能接到上次失败位置后面。
            s.pos = 0;
            shared.downloaded.store(0, Ordering::Relaxed);
        }
        (s.start + s.pos, s.end)
    };
    if end != u64::MAX && start >= end {
        shared.segments.lock().unwrap().segments[idx].state = SegmentState::Done;
        return Ok(());
    }

    let mut headers = shared.header_map.clone();
    let sync_probe = shared.sync_probe.lock().unwrap().clone();
    if let Some(info) = &sync_probe
        && shared.sync_state.lock().unwrap().pending
        && let Some(etag) = info.etag.as_ref().filter(|etag| crate::sync::strong_etag(etag))
    {
        headers.insert(
            header::IF_MATCH,
            header::HeaderValue::from_str(etag).map_err(|_| Error::UnsafeSync("远端 ETag 无效".into()))?,
        );
    }
    if resumable {
        let range = if end == u64::MAX { format!("bytes={start}-") } else { format!("bytes={start}-{}", end - 1) };
        headers.insert(header::RANGE, header::HeaderValue::from_str(&range).expect("引擎产生合法 Range"));
    }

    let mut resp = tokio::select! {
        r = network.get(&shared.url, &headers) => r?,
        _ = cancel.cancelled() => return Err(Error::Cancelled),
    };
    let status = resp.status();
    if resumable && crate::probe::range_rejected(status) {
        return Err(Error::RangeNotSupported);
    }
    if !status.is_success() {
        return Err(crate::network::status_error(status, resp.headers()));
    }
    if let Some(name) = crate::probe::unexpected_html(&shared.url, crate::probe::mime_type(resp.headers()).as_deref()) {
        return Err(Error::HtmlInsteadOfFile(name));
    }
    let sync_pending = sync_probe.is_some() && shared.sync_state.lock().unwrap().pending;
    if let Some(info) = &sync_probe {
        if sync_pending {
            sync::validate_response(info, &resp, start, end)?;
        } else if !sync::validators_match(info, &resp)
            && let Some(probe) = shared.sync_probe.lock().unwrap().as_mut()
        {
            probe.etag = None;
            probe.last_modified = None;
        }
    }
    // 要求了 Range 却拿到 200：只有原本就请求整个文件时才可直接使用。
    if resumable && status != StatusCode::PARTIAL_CONTENT && (start != 0 || shared.total() != Some(end)) {
        return Err(Error::RangeNotSupported);
    }
    let response_end = if sync_pending { None } else { check_segment_response(shared, &resp, start, end, resumable)? };
    if restart_full {
        shared.resumable.store(false, Ordering::Relaxed);
        reset_to_single(inner, shared)?;
        shared.segments.lock().unwrap().segments[idx].state = SegmentState::Active;
    }

    let expected_end = response_end.or_else(|| shared.total());
    let verify_eof = resp.content_length().is_none();
    let mut pos = start;
    loop {
        let chunk = tokio::select! {
            c = resp.chunk() => c?,
            _ = cancel.cancelled() => return Err(Error::Cancelled),
        };
        let Some(chunk) = chunk else { break };
        if let Some(limit) = expected_end {
            let remaining = limit.saturating_sub(pos);
            let overrun = || if response_end.is_some() { Error::RangeMismatch } else { remote_changed(shared) };
            if chunk.len() as u64 > remaining {
                return Err(overrun());
            }
            if verify_eof && chunk.len() as u64 == remaining {
                // 无 Content-Length 时，确认正文确实结束后才写最后一块，否则断点会把截短的文件记为已完成。
                let extra = tokio::select! {
                    c = resp.chunk() => c?,
                    _ = cancel.cancelled() => return Err(Error::Cancelled),
                };
                if extra.is_some() {
                    return Err(overrun());
                }
            }
        }

        write_chunk(inner, shared, file, idx, &chunk, &mut pos, cancel).await?;
        let reached_end = {
            let map = shared.segments.lock().unwrap();
            let seg = map.segments[idx];
            seg.end != u64::MAX && pos >= seg.end
        };
        if reached_end || (verify_eof && expected_end == Some(pos)) {
            break;
        }
    }

    let mut map = shared.segments.lock().unwrap();
    let seg = &mut map.segments[idx];
    if seg.end == u64::MAX {
        // 流式结束：此时才知道总大小。上一次失败的尝试可能写得更长，按本次实际长度截断。
        file.set_len(pos)?;
        seg.end = pos;
        shared.total.store(pos, Ordering::Relaxed);
    }
    if seg.is_done() {
        seg.state = SegmentState::Done;
        Ok(())
    } else if response_end == Some(pos) && pos > start {
        // CDN 可能限制每个响应的字节数。完整收到了声明的这一段，剩余范围是新工作，不计作失败重试。
        seg.state = SegmentState::Pending;
        Ok(())
    } else {
        Err(Error::ShortRead)
    }
}

fn remote_changed(shared: &TaskShared) -> Error {
    shared.entity_changed.store(true, Ordering::Relaxed);
    // 重启后内存标记不在了：让下一次探测必须以强 ETag 和大小重新证明旧片段可用。
    shared.source_changed.store(true, Ordering::Relaxed);
    Error::RemoteChanged
}

/// 写入前确认这个响应就是所请求的那一段、且来自本次运行认定的那一份远端文件。
/// 多连接下载把多个响应拼进同一个文件，任何一个响应错位或换了版本，结果都是静默损坏。
fn check_segment_response(
    shared: &TaskShared,
    response: &crate::network::NetworkResponse,
    start: u64,
    end: u64,
    ranged: bool,
) -> Result<Option<u64>> {
    let headers = response.headers();
    let partial = response.status() == StatusCode::PARTIAL_CONTENT;
    let response_end = if partial {
        // 验证请求发出时的边界，后续动态切分只影响本连接实际写入的字节数。
        match crate::probe::content_range_bounds(headers) {
            Some((first, last)) if ranged && first == start && last < end => Some(last + 1),
            _ => return Err(Error::RangeMismatch),
        }
    } else {
        None
    };
    let response_total = if partial { crate::probe::content_range_total(headers) } else { response.content_length() };
    if let (Some(expected), Some(actual)) = (shared.total(), response_total)
        && expected != actual
    {
        return Err(remote_changed(shared));
    }
    let actual = EntityValidators::of(headers);
    let mut entity = shared.entity.lock().unwrap();
    let change = entity.compare(&actual);
    if change != EntityChange::Same {
        // 这一个响应从第 0 字节起提供整个文件，文件里没有别的响应写入的数据。发请求之后区段
        // 可能已被别的连接切走一半，所以在这里（持有 entity 锁）才判断：切分发生在对方发请求之前，
        // 对方的响应要么已经让区段表多出一段，要么稍后拿这里采纳的验证器来比对。
        let whole_file = start == 0 && (!ranged || shared.segments.lock().unwrap().segments.len() == 1);
        if !whole_file {
            if change == EntityChange::Strong {
                return Err(remote_changed(shared));
            }
            if (change == EntityChange::Modified && modified_when_served(headers))
                || shared.weak_validators.load(Ordering::Relaxed) == WEAK_IGNORED
            {
                return Ok(response_end);
            }
            // 这个响应不写入；已写的片段都与探测结果一致，暂停后仍可续传，所以不动换源标记。
            shared.weak_validators.store(WEAK_MISMATCH, Ordering::Relaxed);
            return Err(Error::RemoteChanged);
        }
        // 整个文件只来自这一个响应，不存在拼接：以它为准，之后的重试也必须与它一致。
        *shared.etag.lock().unwrap() = actual.etag.clone();
        *entity = actual;
    }
    Ok(response_end)
}

/// 协议共享的实际写入计费路径；等待期间不提前持久化尚未写入的字节。
/// 落盘是同步调用；慢盘或杀毒扫描时会占住 tokio 工作线程，拖住其他任务的网络读取。
/// 多线程运行时先把本线程上的其他任务交给别的线程；单线程运行时（测试）直接执行。
fn blocking_io<R>(io: impl FnOnce() -> R) -> R {
    match tokio::runtime::Handle::try_current().map(|handle| handle.runtime_flavor()) {
        Ok(tokio::runtime::RuntimeFlavor::MultiThread) => tokio::task::block_in_place(io),
        _ => io(),
    }
}

async fn write_chunk(
    inner: &Inner,
    shared: &TaskShared,
    file: &File,
    idx: usize,
    chunk: &[u8],
    pos: &mut u64,
    cancel: &CancellationToken,
) -> Result<()> {
    // 先等待限速配额，再预订落盘范围。等待期间不推进区段位置，防止把尚未写入的
    // 字节持久化为断点；取消可以立即释放队列槽位，避免低速设置把停止操作卡住。
    let planned_take = {
        let map = shared.segments.lock().unwrap();
        let end = map.segments[idx].end;
        if end == u64::MAX { chunk.len() as u64 } else { (chunk.len() as u64).min(end.saturating_sub(*pos)) }
    };
    // 同一网络块可跨多个额度窗口写入，剩余字节必须保留，不能丢弃或重新下载。
    let mut offset = 0usize;
    while offset < planned_take as usize {
        let permit = inner.quota.acquire(planned_take as usize - offset, cancel).await?;
        if !shared.limiter.acquire_cancellable(permit.bytes(), cancel).await
            || !inner.limiter.acquire_cancellable(permit.bytes(), cancel).await
        {
            return Err(Error::Cancelled);
        }
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let mut reached_segment_end = false;
        let result = blocking_io(|| {
            permit.write(|allowed| {
                // 窗口等待期间可能发生窃取，在锁内重新核算并预订实际范围。
                let take = {
                    let mut map = shared.segments.lock().unwrap();
                    let seg = &mut map.segments[idx];
                    let available = if seg.end == u64::MAX {
                        allowed as u64
                    } else {
                        (allowed as u64).min(seg.end.saturating_sub(*pos))
                    };
                    seg.pos += available;
                    available as usize
                };
                if take == 0 {
                    reached_segment_end = true;
                    return (0, Ok(()));
                }
                let (written, result) = write_at(file, &chunk[offset..offset + take], *pos);
                if written < take {
                    shared.segments.lock().unwrap().segments[idx].pos -= (take - written) as u64;
                }
                *pos += written as u64;
                offset += written;
                shared.downloaded.fetch_add(written as u64, Ordering::Relaxed);
                (written, result)
            })
        })?;
        if let Some(result) = result {
            result?;
        }
        if reached_segment_end {
            break;
        }
    }
    Ok(())
}

/// 每 250ms 计算一次速度；每 4 次记一个吞吐采样并刷新区段。
async fn speed_ticker(inner: Arc<Inner>, shared: Arc<TaskShared>, cancel: CancellationToken) {
    // 首个 tick 放在 250ms 后（interval 默认立即触发），让吞吐采样落在整秒上
    let period = Duration::from_millis(250);
    let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    let mut last_bytes = shared.downloaded.load(Ordering::Relaxed);
    let mut last_t = Instant::now();
    // 上一个整秒采样点：曲线用真实吞吐而不是平滑后的 EWMA
    let (mut sec_bytes, mut sec_t) = (last_bytes, last_t);
    let mut ewma = 0.0f64;
    let mut tick = 0u32;
    loop {
        tokio::select! {
            _ = interval.tick() => {}
            _ = cancel.cancelled() => return,
        }
        let now = Instant::now();
        let bytes = shared.downloaded.load(Ordering::Relaxed);
        let dt = now.duration_since(last_t).as_secs_f64().max(1e-3);
        let inst = bytes.saturating_sub(last_bytes) as f64 / dt;
        ewma = if ewma == 0.0 { inst } else { ewma * 0.7 + inst * 0.3 };
        shared.set_speed(ewma);
        last_bytes = bytes;
        last_t = now;

        tick += 1;
        if !tick.is_multiple_of(4) {
            continue;
        }
        let sec_dt = now.duration_since(sec_t).as_secs_f64().max(1e-3);
        shared.push_history(bytes.saturating_sub(sec_bytes) as f64 / sec_dt);
        (sec_bytes, sec_t) = (bytes, now);
        if let Some(store) = &inner.store {
            let segments = shared.segments.lock().unwrap().clone();
            if let Err(e) = store.save_progress(shared.id, &segments, bytes) {
                tracing::warn!(task = shared.id.0, "刷新进度失败: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::EntityChange::*;
    use super::EntityValidators;

    fn entity(etag: Option<&str>, last_modified: Option<&str>) -> EntityValidators {
        EntityValidators { etag: etag.map(str::to_owned), last_modified: last_modified.map(str::to_owned) }
    }

    #[test]
    fn only_a_present_and_different_validator_marks_another_version() {
        let probed = entity(Some("\"v1\""), Some("Sun, 11 Oct 2026 12:00:00 GMT"));
        assert_eq!(probed.compare(&entity(Some("\"v1\""), None)), Same);
        assert_eq!(probed.compare(&entity(Some("W/\"v1\""), None)), Same, "弱 ETag 与强 ETag 指同一份内容");
        assert_eq!(probed.compare(&entity(Some("\"v2\""), Some("Sun, 11 Oct 2026 12:00:00 GMT"))), Strong);
        assert_eq!(probed.compare(&entity(Some("W/\"v2\""), None)), WeakEtag, "弱 ETag 不同不是换版本的硬证据");
        assert_eq!(probed.compare(&entity(Some("\"v1\""), Some("Sun, 11 Oct 2026 12:00:01 GMT"))), Same, "ETag 优先");
        assert_eq!(probed.compare(&entity(None, Some("Sun, 11 Oct 2026 12:00:01 GMT"))), Modified);
        assert_eq!(probed.compare(&entity(None, None)), Same, "缺失的验证器不能证明版本变化");
        assert_eq!(entity(None, None).compare(&entity(Some("\"v2\""), None)), Same);
    }

    #[test]
    fn a_last_modified_equal_to_the_response_date_says_nothing_about_the_file() {
        use reqwest::header::{DATE, HeaderMap, HeaderValue, LAST_MODIFIED};
        assert_eq!(super::http_date_secs("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(super::http_date_secs("Sun, 06 Nov 1994 08:49:37 GMT"), Some(784_111_777));
        assert_eq!(super::http_date_secs("Tue, 29 Feb 2028 23:59:59 GMT"), Some(1_835_481_599));
        assert_eq!(super::http_date_secs("Sunday, 06-Nov-94 08:49:37 GMT"), None);
        let headers = |modified: &'static str, served: &'static str| {
            let mut map = HeaderMap::new();
            map.insert(LAST_MODIFIED, HeaderValue::from_static(modified));
            map.insert(DATE, HeaderValue::from_static(served));
            map
        };
        assert!(super::modified_when_served(&headers("Sun, 11 Oct 2026 11:59:59 GMT", "Sun, 11 Oct 2026 12:00:00 GMT")));
        assert!(!super::modified_when_served(&headers("Sun, 11 Oct 2026 11:00:00 GMT", "Sun, 11 Oct 2026 12:00:00 GMT")));
    }
}

#[cfg(test)]
mod blocking_io_tests {
    use super::blocking_io;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    /// 唯一的工作线程卡在慢盘上时，同线程排队的其他任务仍能被调度。
    #[test]
    fn slow_disk_does_not_stall_other_tasks() {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let ticks = Arc::new(AtomicU32::new(0));
        rt.block_on(async {
            let counter = ticks.clone();
            let ticker = tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    counter.fetch_add(1, Ordering::Relaxed);
                }
            });
            let observed = ticks.clone();
            let during = tokio::spawn(async move {
                tokio::task::yield_now().await;
                let before = observed.load(Ordering::Relaxed);
                blocking_io(|| std::thread::sleep(Duration::from_millis(300)));
                observed.load(Ordering::Relaxed) - before
            })
            .await
            .unwrap();
            ticker.abort();
            assert!(during >= 5, "阻塞写盘期间计时任务只推进了 {during} 次");
        });
    }

    #[test]
    fn current_thread_runtime_runs_inline() {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        assert_eq!(rt.block_on(async { blocking_io(|| 7) }), 7);
        assert_eq!(blocking_io(|| 8), 8);
    }
}
