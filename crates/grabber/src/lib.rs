//! UI 无关、默认同源的可恢复站点抓取器。所有网络请求均为不带凭据的 GET。
mod css;
mod html;
mod manifest;
mod renderer;
mod robots;
mod sitemap;
mod srcset;
mod text_encoding;

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, watch};
use tokio_util::sync::CancellationToken;
use url::Url;

const PRIVATE: &str = ".swoop-grabber";
const USER_AGENT: &str = "SwoopGrabber/0.1";
/// Product token matched against robots.txt user-agent lines.
const ROBOTS_AGENT: &str = "SwoopGrabber";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("配置错误：{0}")]
    Config(String),
    #[error("项目文件错误：{0}")]
    Project(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}
pub type Result<T> = std::result::Result<T, Error>;

/// Resource discovery choices; old projects receive the compatible defaults.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureOptions {
    pub scripts: bool,
    pub media: bool,
    pub embedded_documents: bool,
    pub manifests: bool,
    /// Common data-src/data-original/data-srcset image attributes.
    pub lazy_images: bool,
    /// Removes script elements only; this is not an HTML sanitizer or sandbox.
    pub strip_scripts_from_mirror: bool,
    /// Pages listed by the start origin's sitemaps (robots.txt `Sitemap:` lines,
    /// else `/sitemap.xml`), fetched like any other entry.
    pub sitemaps: bool,
}
impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            scripts: true,
            media: true,
            embedded_documents: true,
            manifests: true,
            lazy_images: true,
            strip_scripts_from_mirror: false,
            sitemaps: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum PageSource {
    #[default]
    Network,
    RenderedSnapshot,
    BrowserRendered,
}

/// Optional isolated Chromium rendering. Only enabled through explicit project configuration.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct RenderOptions {
    pub enabled: bool,
    pub executable: PathBuf,
    pub every_html_page: bool,
    pub timeout_secs: u64,
    pub virtual_time_ms: u64,
    pub max_dom_bytes: u64,
    /// Browser proxy response bytes, including TLS framing, separate from downloaded object bytes.
    pub max_network_bytes: u64,
}
impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            enabled: false,
            executable: PathBuf::new(),
            every_html_page: false,
            timeout_secs: 30,
            virtual_time_ms: 3000,
            max_dom_bytes: 8 * 1024 * 1024,
            max_network_bytes: 100 * 1024 * 1024,
        }
    }
}

/// A Chromium-based browser installed in a usual location of this system
/// (Edge, Chrome or Chromium), for `RenderOptions::executable`.
pub fn detect_browser() -> Option<PathBuf> {
    browser_candidates().into_iter().find(|path| path.is_absolute() && path.is_file())
}
fn browser_candidates() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        let roots = ["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA"]
            .into_iter()
            .filter_map(std::env::var_os)
            .map(PathBuf::from)
            .collect::<Vec<_>>();
        [r"Microsoft\Edge\Application\msedge.exe", r"Google\Chrome\Application\chrome.exe", r"Chromium\Application\chrome.exe"]
            .into_iter()
            .flat_map(|relative| roots.iter().map(move |root| root.join(relative)))
            .collect()
    }
    #[cfg(target_os = "macos")]
    {
        let mut roots = vec![PathBuf::from("/Applications")];
        roots.extend(std::env::var_os("HOME").map(|home| PathBuf::from(home).join("Applications")));
        [("Google Chrome.app", "Google Chrome"), ("Microsoft Edge.app", "Microsoft Edge"), ("Chromium.app", "Chromium")]
            .into_iter()
            .flat_map(|(app, binary)| roots.iter().map(move |root| root.join(app).join("Contents/MacOS").join(binary)))
            .collect()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let dirs = std::env::var_os("PATH").map(|path| std::env::split_paths(&path).collect::<Vec<_>>()).unwrap_or_default();
        ["google-chrome", "google-chrome-stable", "chromium", "chromium-browser", "microsoft-edge"]
            .into_iter()
            .flat_map(|name| dirs.iter().map(move |dir| dir.join(name)))
            .collect()
    }
}

/// Upstream proxy for crawl requests and the renderer's HTTPS tunnels. It is
/// an application network setting, so it is not stored in the project.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum UpstreamProxy {
    /// Proxy environment variables, else the operating system's proxy settings.
    #[default]
    System,
    Direct,
    /// An http, socks5 or socks5h proxy URL and the hosts, domain suffixes or
    /// IP ranges that bypass it.
    Manual { url: String, bypass: Vec<String> },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct GrabberConfig {
    pub start_url: String,
    pub output_dir: PathBuf,
    pub max_depth: u32,
    /// 包括 HTML 页面和资源文件。
    pub max_pages: usize,
    /// 接纳到预算中的响应体字节，包括 robots、失败/取消请求；重启后累计。
    pub max_total_bytes: u64,
    pub concurrency: usize,
    /// 额外允许的精确域名；空列表表示仅起始 origin（包括端口）。
    pub allowed_domains: Vec<String>,
    /// 空列表允许所有静态资源；非空仅允许这些扩展名，不限制页面导航。
    pub resource_extensions: Vec<String>,
    pub respect_robots: bool,
    pub max_file_bytes: u64,
    pub request_timeout_secs: u64,
    pub capture: CaptureOptions,
    /// Case-sensitive URL or path globs; '*' matches any sequence, '?' one character.
    pub excluded_url_patterns: Vec<String>,
    pub max_redirects: u32,
    pub render: RenderOptions,
}
impl Default for GrabberConfig {
    fn default() -> Self {
        Self {
            start_url: String::new(),
            output_dir: PathBuf::new(),
            max_depth: 2,
            max_pages: 200,
            max_total_bytes: 100 * 1024 * 1024,
            concurrency: 4,
            allowed_domains: vec![],
            resource_extensions: vec![],
            respect_robots: true,
            max_file_bytes: 16 * 1024 * 1024,
            request_timeout_secs: 20,
            capture: CaptureOptions::default(),
            excluded_url_patterns: vec![],
            max_redirects: 5,
            render: RenderOptions::default(),
        }
    }
}
impl GrabberConfig {
    /// Checks a configuration that is about to be used: structure plus the
    /// browser executable, which must exist when rendering is enabled.
    fn validate(&self) -> Result<Url> {
        let start = self.check()?;
        if self.render.enabled && !self.render.executable.is_file() {
            return Err(Error::Config(format!("找不到动态渲染浏览器：{}", self.render.executable.display())));
        }
        Ok(start)
    }

    /// Structural checks only. Saved projects are loaded with this so a project
    /// whose browser moved or was uninstalled can still be opened and edited.
    fn check(&self) -> Result<Url> {
        let start = canonical(&self.start_url).map_err(Error::Config)?;
        if self.output_dir.as_os_str().is_empty() {
            return Err(Error::Config("请选择输出目录".into()));
        }
        if self.max_pages == 0
            || self.max_pages > 100_000
            || self.max_depth > 100
            || !(1..=16).contains(&self.concurrency)
            || self.max_total_bytes == 0
            || !(1..=256 * 1024 * 1024).contains(&self.max_file_bytes)
            || !(1..=120).contains(&self.request_timeout_secs)
        {
            return Err(Error::Config(
                "页数需 1–100000、深度 0–100、并发 1–16、字节上限大于零、单文件不超过 256 MiB、超时 1–120 秒".into(),
            ));
        }
        if self.max_redirects > 20
            || self.excluded_url_patterns.len() > 100
            || self
                .excluded_url_patterns
                .iter()
                .any(|pattern| pattern.is_empty() || pattern.len() > 2048 || pattern.chars().any(char::is_control))
        {
            return Err(Error::Config("重定向上限 0–20；最多 100 条非空 URL 排除规则，每条不超过 2048 字节".into()));
        }
        if self.render.enabled
            && (!self.render.executable.is_absolute()
                || !(1..=120).contains(&self.render.timeout_secs)
                || !(100..=60_000).contains(&self.render.virtual_time_ms)
                || !(1..=64 * 1024 * 1024).contains(&self.render.max_dom_bytes)
                || self.render.max_network_bytes == 0)
        {
            return Err(Error::Config("动态渲染需浏览器可执行文件绝对路径，超时 1–120 秒、虚拟时间 100–60000 毫秒、DOM 1 字节–64 MiB、浏览器流量预算大于零".into()));
        }
        for domain in &self.allowed_domains {
            if domain.is_empty() || domain.contains(['/', ':', '@', '*']) || url::Host::parse(domain).is_err() {
                return Err(Error::Config(format!("允许域名无效：{domain}")));
            }
        }
        Ok(start)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum PageState {
    Pending,
    Downloaded,
    Failed(String),
    Skipped(String),
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PageRecord {
    pub url: String,
    #[serde(default)]
    pub source: PageSource,
    /// Declared by link rel=manifest; not guessed from arbitrary JSON bodies.
    #[serde(default)]
    pub manifest: bool,
    /// A sitemap file: crawl input only, not written to the mirror.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sitemap: bool,
    pub depth: u32,
    pub state: PageState,
    pub final_url: Option<String>,
    pub content_type: Option<String>,
    /// 已确认的 HTML/CSS 原始字符集；旧项目默认为重新检查声明。
    #[serde(default)]
    pub encoding: Option<String>,
    /// Encoding of the page or stylesheet that first referenced this entry. A
    /// stylesheet without a BOM, HTTP charset or @charset is read with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub referrer_encoding: Option<String>,
    pub bytes: u64,
    /// 项目私有对象名，仅哈希字符；不接受网页文件名作为本地路径。
    pub object: Option<String>,
    pub sha256: Option<String>,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum ProjectStatus {
    Ready,
    Running,
    Complete,
    Cancelled,
    Limited,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProjectSnapshot {
    pub config: GrabberConfig,
    pub revision: u64,
    pub status: ProjectStatus,
    pub pages: Vec<PageRecord>,
    pub received_bytes: u64,
    #[serde(default)]
    pub rendered_network_bytes: u64,
    pub skipped_links: u64,
    #[serde(default)]
    pub page_limit_reached: bool,
    pub mirror_dir: Option<PathBuf>,
    pub entry_path: Option<PathBuf>,
    /// Digest of the entries and options `mirror_dir` was generated from; a run
    /// with the same digest keeps that mirror instead of writing a new one.
    #[serde(default)]
    pub mirror_source: Option<String>,
}
impl ProjectSnapshot {
    pub fn downloaded(&self) -> usize {
        self.pages.iter().filter(|page| page.state == PageState::Downloaded).count()
    }
    pub fn failed(&self) -> usize {
        self.pages.iter().filter(|page| matches!(page.state, PageState::Failed(_))).count()
    }
}

/// Complete state files kept on disk; older ones are removed after each save.
const KEEP_STATES: usize = 3;
/// A running crawl persists its state at most this often (and always when it ends).
const PERSIST_EVERY: Duration = Duration::from_secs(1);
/// A running crawl publishes progress snapshots at most this often.
const PUBLISH_EVERY: Duration = Duration::from_millis(100);

pub struct Grabber {
    state: ProjectSnapshot,
    updates: watch::Sender<ProjectSnapshot>,
    /// URL → position in `state.pages`; kept in step with every push.
    index: HashMap<String, usize>,
    /// Pending entries ordered by (`rank`, position); rebuilt when a run starts.
    frontier: BTreeSet<(u32, usize)>,
    /// Saved entries whose links are read (again) before the run goes on: every
    /// saved text entry when a run starts, and a saved entry once a link names
    /// it a sitemap or manifest.
    reread: VecDeque<usize>,
    persisted: Option<Instant>,
    published: Option<Instant>,
    proxy: UpstreamProxy,
}
impl Grabber {
    fn from_state(state: ProjectSnapshot, index: HashMap<String, usize>) -> Self {
        let (updates, _) = watch::channel(state.clone());
        Self {
            state,
            updates,
            index,
            frontier: BTreeSet::new(),
            reread: VecDeque::new(),
            persisted: None,
            published: None,
            proxy: UpstreamProxy::default(),
        }
    }

    /// Proxy used by the following runs.
    pub fn set_proxy(&mut self, proxy: UpstreamProxy) {
        self.proxy = proxy;
    }

    /// 含文件系统访问，请在应用后台线程调用。
    pub fn create(mut config: GrabberConfig) -> Result<Self> {
        let start = config.validate()?;
        config.start_url = start.to_string();
        std::fs::create_dir_all(&config.output_dir)?;
        config.output_dir = dunce::canonicalize(&config.output_dir)?;
        let private = config.output_dir.join(PRIVATE);
        std::fs::create_dir(&private)
            .map_err(|e| Error::Project(format!("无法创建项目（已有项目请使用 open）：{e}")))?;
        std::fs::create_dir(private.join("objects"))?;
        let index = HashMap::from([(start.to_string(), 0)]);
        let state = ProjectSnapshot {
            config,
            revision: 0,
            status: ProjectStatus::Ready,
            pages: vec![pending(start, 0)],
            received_bytes: 0,
            rendered_network_bytes: 0,
            skipped_links: 0,
            page_limit_reached: false,
            mirror_dir: None,
            entry_path: None,
            mirror_source: None,
        };
        let mut grabber = Self::from_state(state, index);
        grabber.save()?;
        Ok(grabber)
    }

    /// 从最近一个完整状态快照恢复；不会改写已有下载文件。
    pub fn open(project_dir: impl AsRef<Path>) -> Result<Self> {
        // dunce keeps `\\?\` only where Windows needs it, so saved, displayed and
        // revealed paths stay ordinary drive paths.
        let root = dunce::canonicalize(project_dir.as_ref())?;
        let private = root.join(PRIVATE);
        ensure_real_dir(&private)?;
        ensure_real_dir(&private.join("objects"))?;
        let mut snapshots = state_files(&private)?;
        snapshots.sort_by_key(|(revision, _)| std::cmp::Reverse(*revision));
        let mut state = None;
        for (revision, path) in snapshots {
            // A running instance prunes old snapshots; one listed above may be gone.
            let bytes = match std::fs::metadata(&path) {
                Ok(metadata) if metadata.len() > 128 * 1024 * 1024 => continue,
                Ok(_) => match std::fs::read(&path) {
                    Ok(bytes) => bytes,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error.into()),
                },
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            if let Ok(parsed) = serde_json::from_slice::<ProjectSnapshot>(&bytes)
                && parsed.revision == revision
            {
                state = Some(parsed);
                break;
            }
        }
        let mut state = state.ok_or_else(|| Error::Project("没有可恢复的完整状态快照".into()))?;
        state.config.output_dir = root;
        state.config.check()?;
        // Projects saved before dunce stored verbatim `\\?\` mirror paths.
        for path in [&mut state.mirror_dir, &mut state.entry_path].into_iter().flatten() {
            *path = dunce::simplified(path).to_path_buf();
        }
        if state.mirror_dir.as_ref().is_some_and(|path| !path.starts_with(&state.config.output_dir)) {
            state.mirror_dir = None;
            state.entry_path = None;
        }
        if state
            .entry_path
            .as_ref()
            .is_some_and(|path| state.mirror_dir.as_ref().is_none_or(|dir| path.parent() != Some(dir.as_path())))
        {
            state.entry_path = None;
        }
        if state.pages.len() > state.config.max_pages {
            return Err(Error::Project("任务条目超过配置上限".into()));
        }
        let mut index = HashMap::with_capacity(state.pages.len());
        for (position, page) in state.pages.iter_mut().enumerate() {
            let parsed = canonical(&page.url).map_err(Error::Project)?;
            if parsed.as_str() != page.url || index.insert(page.url.clone(), position).is_some() {
                return Err(Error::Project("状态含不规范或重复 URL".into()));
            }
            if page.state == PageState::Downloaded
                && let Err(error) = verified_object(&private, page)
            {
                page.state = PageState::Failed(error.to_string());
            }
        }
        if state.status == ProjectStatus::Running {
            state.status = ProjectStatus::Ready;
        }
        Ok(Self::from_state(state, index))
    }

    pub fn snapshot(&self) -> ProjectSnapshot {
        self.state.clone()
    }
    pub fn subscribe(&self) -> watch::Receiver<ProjectSnapshot> {
        self.updates.subscribe()
    }

    /// Import a DOM snapshot exported after browser rendering. This never starts a
    /// browser, executes JavaScript or imports browser cookies. `url` must already
    /// be a project entry so snapshots cannot bypass page/depth limits. Network
    /// discovery happens during the next `run` with the normal scope/robots rules.
    pub fn import_rendered_html(&mut self, url: &str, html: &str) -> Result<()> {
        let _lock = project_lock(&self.private())?;
        if Self::open(&self.state.config.output_dir)?.state.revision != self.state.revision {
            return Err(Error::Project("项目已被其他实例更新，请重新打开后导入快照".into()));
        }
        let url = canonical(url).map_err(Error::Config)?;
        let start = self.state.config.check()?;
        if !allowed_url(&self.state.config, &start, &url) {
            return Err(Error::Config("快照 URL 超出项目允许范围或被排除".into()));
        }
        let index = *self
            .index
            .get(url.as_str())
            .ok_or_else(|| Error::Config("先将该页面加入项目；快照仅可替换已有页面条目".into()))?;
        // A sitemap entry is read as sitemap XML on every run, so HTML stored for it
        // could only fail there; sitemaps are crawl input, not pages.
        if self.state.pages[index].sitemap {
            return Err(Error::Config("站点地图不是页面，不能导入 HTML 快照".into()));
        }
        let bytes = html.as_bytes();
        if bytes.is_empty() || bytes.len() as u64 > self.state.config.max_file_bytes {
            return Err(Error::Config("HTML 快照不能为空或超过单文件上限".into()));
        }
        html::links(html, &url, &self.state.config.capture).map_err(Error::Config)?;
        let sha256 = hash(bytes);
        let page = &self.state.pages[index];
        if page.source == PageSource::RenderedSnapshot
            && page.sha256.as_deref() == Some(&sha256)
            && page.state == PageState::Downloaded
        {
            verified_object(&self.private(), page)?;
            return Ok(());
        }
        let used = self
            .state
            .received_bytes
            .checked_add(bytes.len() as u64)
            .filter(|bytes| *bytes <= self.state.config.max_total_bytes)
            .ok_or_else(|| Error::Config("HTML 快照超过项目剩余字节预算".into()))?;
        let object = format!("{}-{sha256}.raw", hash(url.as_str().as_bytes()));
        write_unique_or_same(&self.private().join("objects").join(&object), bytes)?;
        let previous = self.state.clone();
        let page = &mut self.state.pages[index];
        page.source = PageSource::RenderedSnapshot;
        page.manifest = false;
        page.state = PageState::Downloaded;
        page.final_url = Some(url.to_string());
        page.content_type = Some("text/html".into());
        page.encoding = Some("UTF-8".into());
        page.bytes = bytes.len() as u64;
        page.object = Some(object);
        page.sha256 = Some(sha256);
        self.state.received_bytes = used;
        self.state.status = ProjectStatus::Ready;
        // The preceding mirror represents a previous snapshot. Generate a new
        // generation on run rather than claiming that old files are up to date.
        self.state.entry_path = None;
        self.state.mirror_dir = None;
        if let Err(error) = self.save() {
            self.state = previous;
            return Err(error);
        }
        Ok(())
    }

    /// 仅改变限制/过滤配置，起始网址与项目目录不能改变；可提高预算后继续。
    pub fn update_config(&mut self, mut config: GrabberConfig) -> Result<()> {
        let _lock = project_lock(&self.private())?;
        if Self::open(&self.state.config.output_dir)?.state.revision != self.state.revision {
            return Err(Error::Project("项目已被其他实例更新，请重新打开后调整配置".into()));
        }
        config.validate()?;
        if canonical(&config.start_url).map_err(Error::Config)?.as_str() != self.state.config.start_url {
            return Err(Error::Config(format!("已有项目的起始网址不能改为其他网址（项目为 {}）", self.state.config.start_url)));
        }
        if dunce::canonicalize(&config.output_dir).ok().as_ref() != Some(&self.state.config.output_dir) {
            return Err(Error::Config(format!(
                "已有项目的目录不能更改（项目位于 {}）",
                self.state.config.output_dir.display()
            )));
        }
        if config.max_pages < self.state.pages.len() {
            return Err(Error::Config(format!("页面与资源上限不能小于项目现有的 {} 个条目", self.state.pages.len())));
        }
        config.start_url = self.state.config.start_url.clone();
        config.output_dir = self.state.config.output_dir.clone();
        if config.render.enabled && config.render != self.state.config.render {
            for page in &mut self.state.pages {
                if page.source == PageSource::BrowserRendered
                    && (config.render.every_html_page || page.url == config.start_url)
                {
                    page.state = PageState::Pending;
                }
            }
        }
        self.state.config = config;
        self.save()
    }

    /// 下载失败可在下次 run 重试；完成对象校验后复用。取消不删除已完成对象。
    pub async fn run(&mut self, cancel: CancellationToken) -> Result<ProjectSnapshot> {
        let _lock = project_lock(&self.private())?;
        // 取得独占锁后重新载入，防止旧实例在另一实例完成后重置预算/重复抓取。
        let reopened = Self::open(&self.state.config.output_dir)?;
        self.state = reopened.state;
        self.index = reopened.index;
        let config = self.state.config.clone();
        let start = config.validate()?;
        let mut client = Client::builder()
            .user_agent(USER_AGENT)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(config.request_timeout_secs));
        let tunnel = match &self.proxy {
            UpstreamProxy::System => Some(hyper_util::client::proxy::matcher::Matcher::from_system()),
            UpstreamProxy::Direct => {
                client = client.no_proxy();
                None
            }
            UpstreamProxy::Manual { url, bypass } => {
                let bypass = bypass.join(",");
                let proxy = reqwest::Proxy::all(url.as_str())
                    .map_err(|error| Error::Config(format!("代理地址无效：{error}")))?
                    .no_proxy(reqwest::NoProxy::from_string(&bypass));
                client = client.no_proxy().proxy(proxy);
                Some(hyper_util::client::proxy::matcher::Matcher::builder().all(url.as_str()).no(bypass).build())
            }
        };
        let client = client.build().map_err(|error| Error::Config(error.to_string()))?;
        // Browser profiles of this project. Any left by an interrupted run are
        // removed now that this run holds the project lock; files a stray
        // process still holds are retried by the next run.
        let profiles = render_profiles(&config.output_dir);
        let _ = std::fs::remove_dir_all(&profiles);
        let _remove_profiles = RemoveWhenEmpty(profiles.clone());
        let stop = cancel.child_token();
        // Whatever way run() ends, in-flight fetches and renderer proxies stop with it.
        let _stop_on_exit = stop.clone().drop_guard();
        let context = Arc::new(Context {
            config,
            start,
            client,
            stop: stop.clone(),
            used: AtomicU64::new(self.state.received_bytes),
            rendered_used: AtomicU64::new(self.state.rendered_network_bytes),
            limited: AtomicBool::new(false),
            robots: Mutex::new(HashMap::new()),
            pace: Default::default(),
            renders: tokio::sync::Semaphore::new(renderer::MAX_RENDERS),
            profiles,
            tunnel,
        });
        for page in &mut self.state.pages {
            if page.source == PageSource::Network
                && context.config.render.enabled
                && is_html(page.content_type.as_deref().unwrap_or(""))
                && (context.config.render.every_html_page || page.url == context.config.start_url)
            {
                page.state = PageState::Pending;
            }
            if matches!(page.state, PageState::Failed(_) | PageState::Skipped(_)) {
                page.state = PageState::Pending;
            }
        }
        self.state.skipped_links = 0;
        self.state.page_limit_reached = false;
        // Seeded first, so a saved file the sitemaps name is read as one below.
        if context.config.capture.sitemaps && !cancel.is_cancelled() {
            self.seed_sitemaps(&context).await;
        }
        // 从已完成 HTML/CSS 重建链接，以便提高预算后继续，无需重复下载。
        self.reread = (0..self.state.pages.len())
            .filter(|&index| {
                let page = &self.state.pages[index];
                page.state == PageState::Downloaded && is_text_resource(page)
            })
            .collect();
        self.read_queued(&context, &cancel)?;
        self.state.status = ProjectStatus::Running;
        self.save()?;
        self.frontier = self
            .state
            .pages
            .iter()
            .enumerate()
            .filter(|(_, page)| page.state == PageState::Pending)
            .map(|(index, page)| (rank(page), index))
            .collect();
        // Breadth first: an entry starts only when nothing of a lower rank is
        // still in flight, so a page is expanded at its smallest depth. Within a
        // rank the workers stay busy instead of waiting for the slowest of a batch.
        let mut jobs = tokio::task::JoinSet::new();
        let mut in_flight = HashMap::<usize, u32>::new();
        loop {
            while !cancel.is_cancelled()
                && !context.limited.load(Ordering::Acquire)
                && in_flight.len() < context.config.concurrency
                && let Some(&(rank, index)) = self.frontier.first()
                && in_flight.values().all(|running| *running >= rank)
            {
                self.frontier.pop_first();
                in_flight.insert(index, rank);
                let ctx = context.clone();
                let url = self.state.pages[index].url.clone();
                let sitemap = self.state.pages[index].sitemap;
                jobs.spawn(async move { (index, fetch(&ctx, &url, sitemap).await) });
            }
            let Some(result) = jobs.join_next().await else {
                break;
            };
            let (index, result) = result.map_err(|error| Error::Project(format!("抓取任务中断：{error}")))?;
            in_flight.remove(&index);
            match result {
                Ok(fetched) => {
                    self.accept(index, fetched, &context)?;
                    self.read_queued(&context, &cancel)?;
                }
                Err(FetchError::Cancelled) => {}
                Err(FetchError::Denied(error)) => self.state.pages[index].state = PageState::Skipped(error),
                // A sitemap the site does not offer (often the guessed /sitemap.xml) is not a failure.
                Err(FetchError::Missing(error)) if self.state.pages[index].sitemap => {
                    self.state.pages[index].state = PageState::Skipped(format!("站点未提供该站点地图（{error}）"));
                }
                Err(FetchError::Failed(error) | FetchError::Missing(error)) => {
                    self.state.pages[index].state = PageState::Failed(error);
                }
            }
            self.state.received_bytes = context.used.load(Ordering::Acquire);
            self.state.rendered_network_bytes = context.rendered_used.load(Ordering::Acquire);
            self.checkpoint()?;
        }
        self.state.received_bytes = context.used.load(Ordering::Acquire);
        self.state.rendered_network_bytes = context.rendered_used.load(Ordering::Acquire);
        self.state.status = if cancel.is_cancelled() {
            ProjectStatus::Cancelled
        } else if context.limited.load(Ordering::Acquire) || self.state.page_limit_reached {
            ProjectStatus::Limited
        } else {
            ProjectStatus::Complete
        };
        self.render_mirror()?;
        self.save()?;
        Ok(self.snapshot())
    }

    fn accept(&mut self, index: usize, fetched: Fetched, context: &Context) -> Result<()> {
        let url_hash = hash(self.state.pages[index].url.as_bytes());
        let sha256 = hash(&fetched.body);
        let object = format!("{url_hash}-{sha256}.raw");
        let path = self.private().join("objects").join(&object);
        write_unique_or_same(&path, &fetched.body)?;
        let page = &mut self.state.pages[index];
        page.state = PageState::Downloaded;
        page.source = fetched.source;
        page.final_url = Some(fetched.url.to_string());
        page.content_type = Some(fetched.content_type.clone());
        page.bytes = fetched.body.len() as u64;
        page.object = Some(object);
        page.sha256 = Some(sha256);
        let depth = page.depth;
        if is_text_resource(page) {
            let kind = text_kind(page).expect("filtered text resource");
            let max = context.config.max_file_bytes;
            let referrer = page.referrer_encoding.as_deref();
            let (text, encoding) = match resource_text(kind, &fetched.body, fetched.charset.as_deref(), referrer, max)
            {
                Ok(decoded) => decoded,
                Err(error) => {
                    page.state = PageState::Failed(error);
                    return Ok(());
                }
            };
            page.encoding = Some(encoding.clone());
            if let Err(error) = self.discover(&text, &fetched.url, depth, kind, &encoding, context) {
                self.state.pages[index].state = PageState::Failed(error.to_string());
            }
        }
        Ok(())
    }

    /// Reads the entries in `reread`, and those that reading them queues.
    fn read_queued(&mut self, context: &Context, cancel: &CancellationToken) -> Result<()> {
        while !cancel.is_cancelled()
            && let Some(index) = self.reread.pop_front()
        {
            if self.state.pages[index].state == PageState::Downloaded {
                self.read_saved(index, context)?;
            }
        }
        Ok(())
    }

    /// Reads the links of a saved text entry again. An entry that no longer reads
    /// as its kind (a lower file limit, or a URL since declared a sitemap or
    /// manifest) fails as a fresh download would, without ending the run.
    fn read_saved(&mut self, index: usize, context: &Context) -> Result<()> {
        let page = &self.state.pages[index];
        let Some(kind) = text_kind(page) else {
            return Ok(());
        };
        let bytes = verified_object(&self.private(), page)?;
        let url = canonical(page.final_url.as_deref().unwrap_or(&page.url)).map_err(Error::Project)?;
        let depth = page.depth;
        let failure =
            match resource_text(kind, &bytes, page.encoding.as_deref(), None, context.config.max_file_bytes) {
                Ok((text, encoding)) => {
                    self.discover(&text, &url, depth, kind, &encoding, context).err().map(|error| error.to_string())
                }
                Err(error) => Some(error),
            };
        if let Some(error) = failure {
            self.state.pages[index].state = PageState::Failed(error);
        }
        Ok(())
    }

    /// `encoding`: what `text` was decoded with, inherited by stylesheets it references.
    fn discover(
        &mut self,
        text: &str,
        page_url: &Url,
        depth: u32,
        kind: TextKind,
        encoding: &str,
        context: &Context,
    ) -> Result<()> {
        let links = match kind {
            TextKind::Html | TextKind::Svg => {
                html::links(text, page_url, &context.config.capture).map_err(Error::Project)?
            }
            TextKind::Css => css::links(text, page_url),
            TextKind::Manifest => manifest::links(text, page_url).map_err(Error::Project)?,
            TextKind::Sitemap if context.config.capture.sitemaps => {
                sitemap::links(text, page_url).map_err(Error::Project)?
            }
            TextKind::Sitemap => vec![],
        };
        let referrer = matches!(kind, TextKind::Html | TextKind::Svg | TextKind::Css).then_some(encoding);
        self.add_links(links, depth, referrer, context);
        Ok(())
    }

    /// Queues sitemaps of the start origin: its robots.txt `Sitemap:` lines in
    /// scope, else `/sitemap.xml`. Robots rules, budgets and limits apply to
    /// them when they are fetched like any other entry.
    async fn seed_sitemaps(&mut self, context: &Context) {
        let declared = match robots_for(context, &context.start).await {
            Ok(robots) => robots.sitemaps.clone(),
            Err(_) => vec![],
        };
        let mut sitemaps = declared.into_iter().filter(|url| in_scope(&context.config, &context.start, url)).collect::<Vec<_>>();
        if sitemaps.is_empty()
            && let Ok(default) = context.start.join("/sitemap.xml")
        {
            sitemaps.push(default);
        }
        let links = sitemaps.into_iter().map(|url| html::Link { url, page: false, manifest: false, sitemap: true });
        self.add_links(links.collect(), 0, None, context);
    }

    fn add_links(&mut self, links: Vec<html::Link>, depth: u32, referrer: Option<&str>, context: &Context) {
        for link in links {
            let depth = depth.saturating_add(u32::from(link.page));
            let Ok(url) = canonical(link.url.as_str()) else {
                continue;
            };
            if !allowed(context, &url)
                || depth > context.config.max_depth
                || !resource_allowed(&context.config, &url, link.page || link.sitemap)
            {
                self.state.skipped_links += 1;
                continue;
            }
            if let Some(&index) = self.index.get(url.as_str()) {
                let page = &mut self.state.pages[index];
                let (queued, kind) = (rank(page), (page.manifest, page.sitemap));
                page.depth = page.depth.min(depth);
                page.manifest |= link.manifest;
                page.sitemap |= link.sitemap;
                if rank(page) != queued && self.frontier.remove(&(queued, index)) {
                    self.frontier.insert((rank(page), index));
                }
                // A saved file now named a sitemap or manifest is read as one.
                if page.state == PageState::Downloaded && (page.manifest, page.sitemap) != kind {
                    self.reread.push_back(index);
                }
                if page.referrer_encoding.is_none() && page.state == PageState::Pending {
                    page.referrer_encoding = referrer.map(str::to_owned);
                }
                continue;
            }
            if self.state.pages.len() >= context.config.max_pages {
                self.state.skipped_links += 1;
                self.state.page_limit_reached = true;
                continue;
            }
            let index = self.state.pages.len();
            self.index.insert(url.to_string(), index);
            let mut record = pending(url, depth);
            record.manifest = link.manifest;
            record.sitemap = link.sitemap;
            record.referrer_encoding = referrer.map(str::to_owned);
            self.frontier.insert((rank(&record), index));
            self.state.pages.push(record);
        }
    }

    fn private(&self) -> PathBuf {
        self.state.config.output_dir.join(PRIVATE)
    }

    /// Progress point inside a run: persists at most every `PERSIST_EVERY` and
    /// publishes at most every `PUBLISH_EVERY`. Objects are fsynced before their
    /// records, so a crash only forgets entries completed since the last save;
    /// they are fetched again and their identical objects reused.
    fn checkpoint(&mut self) -> Result<()> {
        let now = Instant::now();
        if self.persisted.is_none_or(|at| now.duration_since(at) >= PERSIST_EVERY) {
            return self.save();
        }
        if self.published.is_none_or(|at| now.duration_since(at) >= PUBLISH_EVERY) {
            self.publish();
        }
        Ok(())
    }

    fn publish(&mut self) {
        self.updates.send_replace(self.state.clone());
        self.published = Some(Instant::now());
    }

    fn save(&mut self) -> Result<()> {
        ensure_real_dir(&self.private())?;
        loop {
            self.state.revision += 1;
            let path = self.private().join(format!("state-{:020}.json", self.state.revision));
            let bytes = serde_json::to_vec(&self.state)?;
            if bytes.len() > 128 * 1024 * 1024 {
                return Err(Error::Project("项目元数据超过 128 MiB 上限".into()));
            }
            match std::fs::OpenOptions::new().write(true).create_new(true).open(path) {
                Ok(mut file) => {
                    file.write_all(&bytes)?;
                    file.sync_all()?;
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        }
        self.persisted = Some(Instant::now());
        self.prune_states()?;
        self.publish();
        Ok(())
    }

    /// Keeps the newest `KEEP_STATES` snapshots up to the current revision so a
    /// torn latest file still has complete predecessors. Newer files are left
    /// alone: they belong to no live instance (runs hold the project lock).
    /// A file that cannot be removed now (e.g. briefly opened by a scanner) is
    /// still listed next time and removed by a later save.
    fn prune_states(&self) -> Result<()> {
        let mut older = state_files(&self.private())?
            .into_iter()
            .filter(|(revision, _)| *revision < self.state.revision)
            .collect::<Vec<_>>();
        older.sort_by_key(|(revision, _)| std::cmp::Reverse(*revision));
        for (_, path) in older.into_iter().skip(KEEP_STATES - 1) {
            let _ = std::fs::remove_file(&path);
        }
        Ok(())
    }

    fn render_mirror(&mut self) -> Result<()> {
        let completed = self
            .state
            .pages
            .iter()
            .filter(|page| page.state == PageState::Downloaded && !page.sitemap)
            .collect::<Vec<_>>();
        if completed.is_empty() {
            return Ok(());
        }
        let source = mirror_source(&completed, &self.state.config);
        if self.state.mirror_source.as_deref() == Some(source.as_str())
            && self.state.mirror_dir.as_ref().is_some_and(|dir| dir.is_dir())
            && self.state.entry_path.as_ref().is_none_or(|entry| entry.is_file())
        {
            return Ok(());
        }
        let mut generation = self.state.revision;
        let mirror = loop {
            let path = self.state.config.output_dir.join(format!("mirror-{generation:020}"));
            match std::fs::create_dir(&path) {
                Ok(()) => break path,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => generation += 1,
                Err(error) => return Err(error.into()),
            }
        };
        let mut entry = None;
        let mut mapping = HashMap::new();
        for page in &completed {
            let file = mirror_name(page, &self.state.config.start_url);
            mapping.insert(page.url.clone(), file.clone());
            if let Some(final_url) = &page.final_url {
                mapping.entry(final_url.clone()).or_insert(file);
            }
        }
        for page in completed {
            let bytes = verified_object(&self.private(), page)?;
            let content = if is_text_resource(page) {
                let kind = text_kind(page).expect("filtered text resource");
                let html = kind == TextKind::Html;
                let (text, _) =
                    text_encoding::decode(&bytes, page.encoding.as_deref(), html, None).map_err(Error::Project)?;
                let url = canonical(page.final_url.as_deref().unwrap_or(&page.url)).map_err(Error::Project)?;
                let rewritten = match kind {
                    TextKind::Html | TextKind::Svg => {
                        html::rewrite(&text, &url, &mapping, &self.state.config.capture).map_err(Error::Project)?
                    }
                    TextKind::Css => css::rewrite(&text, &url, &mapping),
                    TextKind::Manifest => manifest::rewrite(&text, &url, &mapping).map_err(Error::Project)?,
                    TextKind::Sitemap => unreachable!("sitemaps are not mirrored"),
                };
                if kind == TextKind::Manifest { rewritten.into_bytes() } else { text_encoding::utf8_mirror(rewritten) }
            } else {
                bytes
            };
            let path = mirror.join(mirror_name(page, &self.state.config.start_url));
            let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
            file.write_all(&content)?;
            if page.url == self.state.config.start_url {
                entry = Some(path);
            }
        }
        self.state.mirror_dir = Some(mirror);
        self.state.entry_path = entry;
        self.state.mirror_source = Some(source);
        Ok(())
    }
}

/// Mirror output depends on these entry fields and the capture options that
/// rewriting reads only (plus the format version, bumped when mirroring itself
/// changes). Options that only steer discovery act through the entries.
fn mirror_source(completed: &[&PageRecord], config: &GrabberConfig) -> String {
    const FORMAT: u32 = 1;
    let mut digest = Sha256::new();
    let mut field = |value: &str| {
        digest.update(value.len().to_le_bytes());
        digest.update(value.as_bytes());
    };
    field(&FORMAT.to_string());
    field(&config.start_url);
    // Discovery options are hashed at their defaults, so projects that kept
    // those defaults keep the digests of mirrors written before.
    let mirrored = CaptureOptions {
        strip_scripts_from_mirror: config.capture.strip_scripts_from_mirror,
        ..CaptureOptions::default()
    };
    field(&serde_json::to_string(&mirrored).expect("capture options serialize"));
    for page in completed {
        for value in [
            Some(page.url.as_str()),
            page.final_url.as_deref(),
            page.content_type.as_deref(),
            page.encoding.as_deref(),
            page.sha256.as_deref(),
            Some(if page.manifest { "manifest" } else { "-" }),
        ] {
            field(value.unwrap_or("\0"));
        }
    }
    format!("{:x}", digest.finalize())
}

/// `state-<revision>.json` files of a project (symlinks ignored).
fn state_files(private: &Path) -> Result<Vec<(u64, PathBuf)>> {
    Ok(std::fs::read_dir(private)?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let revision = name.strip_prefix("state-")?.strip_suffix(".json")?.parse::<u64>().ok()?;
            (!entry.file_type().ok()?.is_symlink()).then_some((revision, entry.path()))
        })
        .collect())
}

fn pending(url: Url, depth: u32) -> PageRecord {
    PageRecord {
        url: url.to_string(),
        source: PageSource::Network,
        manifest: false,
        sitemap: false,
        depth,
        state: PageState::Pending,
        final_url: None,
        content_type: None,
        encoding: None,
        referrer_encoding: None,
        bytes: 0,
        object: None,
        sha256: None,
    }
}
/// Crawl order: by depth, and within a depth sitemaps last, so the pages a
/// sitemap lists take entry places only after that depth's pages and resources
/// (the start page's stylesheets and images included) have theirs.
fn rank(page: &PageRecord) -> u32 {
    page.depth.saturating_mul(2).saturating_add(u32::from(page.sitemap))
}
fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn canonical(raw: &str) -> std::result::Result<Url, String> {
    let mut url = Url::parse(raw).map_err(|error| error.to_string())?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.as_str().len() > 8192
    {
        return Err("只支持无用户名/密码且不超过 8192 字符的 HTTP(S) URL".into());
    }
    url.set_fragment(None);
    Ok(url)
}
fn is_html(content_type: &str) -> bool {
    matches!(content_type, "text/html" | "application/xhtml+xml")
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum TextKind {
    Html,
    Css,
    Svg,
    Manifest,
    Sitemap,
}
fn text_kind(page: &PageRecord) -> Option<TextKind> {
    if page.sitemap {
        return Some(TextKind::Sitemap);
    }
    if page.manifest {
        return Some(TextKind::Manifest);
    }
    let mime = page.content_type.as_deref().unwrap_or("");
    let ext = Url::parse(page.final_url.as_deref().unwrap_or(&page.url)).ok().and_then(|url| extension(&url));
    if is_html(mime) {
        return Some(TextKind::Html);
    }
    match mime {
        "text/css" => Some(TextKind::Css),
        "image/svg+xml" => Some(TextKind::Svg),
        "application/manifest+json" => Some(TextKind::Manifest),
        "application/json" if ext.as_deref() == Some("webmanifest") => Some(TextKind::Manifest),
        "application/octet-stream" if ext.as_deref() == Some("css") => Some(TextKind::Css),
        "application/octet-stream" if ext.as_deref() == Some("webmanifest") => Some(TextKind::Manifest),
        _ => None,
    }
}
fn is_text_resource(page: &PageRecord) -> bool {
    text_kind(page).is_some()
}
/// Text of a fetched or saved text resource and the encoding it was read with.
fn resource_text(
    kind: TextKind,
    bytes: &[u8],
    charset: Option<&str>,
    referrer: Option<&str>,
    max: u64,
) -> std::result::Result<(String, String), String> {
    match kind {
        TextKind::Sitemap => sitemap::text(bytes, max).map(|text| (text, "UTF-8".into())),
        TextKind::Css => text_encoding::decode(bytes, charset, false, referrer),
        kind => text_encoding::decode(bytes, charset, kind == TextKind::Html, None),
    }
}

fn extension(url: &Url) -> Option<String> {
    url.path_segments()?
        .next_back()?
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .filter(|ext| !ext.is_empty() && ext.len() <= 12 && ext.bytes().all(|byte| byte.is_ascii_alphanumeric()))
}
fn resource_allowed(config: &GrabberConfig, url: &Url, page: bool) -> bool {
    page || config.resource_extensions.is_empty()
        || extension(url).is_some_and(|ext| {
            config.resource_extensions.iter().any(|allowed| allowed.trim_start_matches('.').eq_ignore_ascii_case(&ext))
        })
}
fn mirror_name(page: &PageRecord, start: &str) -> String {
    if page.url == start && is_html(page.content_type.as_deref().unwrap_or("")) {
        return "index.html".into();
    }
    // Browsers pick the type of a file:// resource from its extension, so a
    // stylesheet served from /style.php must be saved as .css. The URL
    // extension only decides for generic or unknown types.
    let mime = page.content_type.as_deref().unwrap_or("");
    let ext = if is_html(mime) {
        "html".into()
    } else {
        mime_extension(mime)
            .map(str::to_owned)
            .or_else(|| Url::parse(&page.url).ok().and_then(|url| extension(&url)))
            .unwrap_or_else(|| "bin".into())
    };
    format!("{}.{}", hash(page.url.as_bytes()), ext)
}
/// File extension for specific MIME types; `None` for generic ones such as
/// text/plain or application/octet-stream.
fn mime_extension(mime: &str) -> Option<&'static str> {
    Some(match mime {
        "text/css" => "css",
        "application/javascript" | "text/javascript" | "application/x-javascript" | "application/ecmascript"
        | "text/ecmascript" => "js",
        "application/json" => "json",
        "application/manifest+json" => "webmanifest",
        "application/xml" | "text/xml" => "xml",
        "application/wasm" => "wasm",
        "application/pdf" => "pdf",
        "image/png" => "png",
        "image/jpeg" | "image/pjpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/avif" => "avif",
        "image/bmp" => "bmp",
        "image/svg+xml" => "svg",
        "image/x-icon" | "image/vnd.microsoft.icon" => "ico",
        "text/vtt" => "vtt",
        "font/woff" | "application/font-woff" => "woff",
        "font/woff2" => "woff2",
        "font/ttf" | "application/x-font-ttf" => "ttf",
        "font/otf" => "otf",
        "audio/mpeg" => "mp3",
        "audio/ogg" => "ogg",
        "audio/wav" | "audio/x-wav" => "wav",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        _ => return None,
    })
}
fn ensure_real_dir(path: &Path) -> Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(Error::Project("项目目录不能是符号链接或普通文件".into()));
    }
    Ok(())
}

struct ProjectLock(std::fs::File);

impl Drop for ProjectLock {
    fn drop(&mut self) {
        // Unix 上子进程仍可能短暂持有同一文件描述，不能只靠最后一次 close 释放 flock。
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

fn project_lock(private: &Path) -> Result<ProjectLock> {
    ensure_real_dir(private)?;
    let path = private.join("run.lock");
    if let Ok(metadata) = std::fs::symlink_metadata(&path)
        && (!metadata.is_file() || metadata.file_type().is_symlink())
    {
        return Err(Error::Project("项目锁不能是符号链接或目录".into()));
    }
    let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
    fs2::FileExt::try_lock_exclusive(&file)
        .map_err(|error| Error::Project(format!("项目已在运行或无法取得独占锁：{error}")))?;
    Ok(ProjectLock(file))
}
fn verified_object(private: &Path, page: &PageRecord) -> Result<Vec<u8>> {
    ensure_real_dir(&private.join("objects"))?;
    let digest = page
        .sha256
        .as_ref()
        .filter(|digest| digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(|| Error::Project("对象校验和缺失".into()))?;
    let expected = format!("{}-{digest}.raw", hash(page.url.as_bytes()));
    if page.object.as_deref() != Some(&expected) {
        return Err(Error::Project("对象路径不合法".into()));
    }
    let path = private.join("objects").join(expected);
    let metadata = std::fs::symlink_metadata(&path)?;
    if !metadata.is_file()
        || metadata.file_type().is_symlink()
        || metadata.len() != page.bytes
        || metadata.len() > 256 * 1024 * 1024
    {
        return Err(Error::Project("对象大小/文件类型已变化".into()));
    }
    let bytes = std::fs::read(path)?;
    if hash(&bytes) != *digest {
        return Err(Error::Project("对象内容已变化，保留原文件".into()));
    }
    Ok(bytes)
}
fn write_unique_or_same(path: &Path, bytes: &[u8]) -> Result<()> {
    ensure_real_dir(path.parent().ok_or_else(|| Error::Project("对象无父目录".into()))?)?;
    match std::fs::OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(mut file) => {
            file.write_all(bytes)?;
            file.sync_all()?;
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let metadata = std::fs::symlink_metadata(path)?;
            if metadata.is_file()
                && !metadata.file_type().is_symlink()
                && metadata.len() == bytes.len() as u64
                && std::fs::read(path)? == bytes
            {
                Ok(())
            } else {
                Err(Error::Project("已有对象不同，拒绝覆盖".into()))
            }
        }
        Err(error) => Err(error.into()),
    }
}

type OriginPace = Arc<Mutex<tokio::time::Instant>>;

struct Context {
    config: GrabberConfig,
    start: Url,
    client: Client,
    stop: CancellationToken,
    used: AtomicU64,
    rendered_used: AtomicU64,
    limited: AtomicBool,
    /// Per origin: parsed robots.txt, or why the origin is treated as disallowed.
    robots: Mutex<HashMap<String, std::result::Result<Arc<robots::Robots>, String>>>,
    /// Per origin: earliest start of the next request under its Crawl-delay.
    pace: std::sync::Mutex<HashMap<String, OriginPace>>,
    renders: tokio::sync::Semaphore,
    /// Parent of the temporary browser profiles of this project.
    profiles: PathBuf,
    /// Upstream proxy choice for renderer CONNECT tunnels; `None` connects directly.
    tunnel: Option<hyper_util::client::proxy::matcher::Matcher>,
}
/// Removes a directory on drop if it is empty by then.
struct RemoveWhenEmpty(PathBuf);
impl Drop for RemoveWhenEmpty {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}
/// Per-project parent of temporary browser profiles, in the user's temp directory.
fn render_profiles(output_dir: &Path) -> PathBuf {
    std::env::temp_dir().join(format!("swoop-render-{}", &hash(output_dir.as_os_str().as_encoded_bytes())[..16]))
}
fn allowed(context: &Context, url: &Url) -> bool {
    allowed_url(&context.config, &context.start, url)
}
fn allowed_url(config: &GrabberConfig, start: &Url, url: &Url) -> bool {
    in_scope(config, start, url) && !excluded(config, url)
}
/// The start origin exactly, or an extra domain on the default HTTP(S) port.
/// Extra domains name hosts only, so other ports (including tunnels to them)
/// stay out of scope.
fn in_scope(config: &GrabberConfig, start: &Url, url: &Url) -> bool {
    url.origin() == start.origin()
        || (url.port().is_none()
            && url
                .host_str()
                .is_some_and(|host| config.allowed_domains.iter().any(|domain| domain.eq_ignore_ascii_case(host))))
}
fn excluded(config: &GrabberConfig, url: &Url) -> bool {
    config.excluded_url_patterns.iter().any(|pattern| {
        glob_matches(pattern, if pattern.starts_with('/') { &url[url::Position::BeforePath..] } else { url.as_str() })
    })
}
fn glob_matches(pattern: &str, value: &str) -> bool {
    let pattern = pattern.as_bytes();
    let value = value.as_bytes();
    let (mut p, mut v, mut star, mut saved) = (0, 0, None, 0);
    while v < value.len() {
        if p < pattern.len() && (pattern[p] == b'?' || pattern[p] == value[v]) {
            p += 1;
            v += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = Some(p);
            p += 1;
            saved = v;
        } else if let Some(index) = star {
            p = index + 1;
            saved += 1;
            v = saved;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}
enum FetchError {
    Cancelled,
    Denied(String),
    Failed(String),
    /// An entry the site does not have: HTTP 404/410, or a page where a sitemap was expected.
    Missing(String),
}
struct Fetched {
    source: PageSource,
    url: Url,
    content_type: String,
    charset: Option<String>,
    body: Vec<u8>,
}

async fn body(
    context: &Context,
    response: &mut reqwest::Response,
    max: u64,
) -> std::result::Result<Vec<u8>, FetchError> {
    let mut bytes = Vec::new();
    loop {
        let next = tokio::select! { biased; _ = context.stop.cancelled() => return Err(FetchError::Cancelled), result = response.chunk() => result };
        let chunk = next.map_err(|error| FetchError::Failed(error.to_string()))?;
        let Some(chunk) = chunk else {
            return Ok(bytes);
        };
        charge(context, chunk.len())?;
        if bytes.len() as u64 + chunk.len() as u64 > max {
            return Err(FetchError::Failed("响应超过单文件字节上限".into()));
        }
        bytes.extend_from_slice(&chunk);
    }
}
/// Reads at most `limit` bytes of a body, charging only what was read.
async fn body_prefix(
    context: &Context,
    response: &mut reqwest::Response,
    limit: usize,
) -> std::result::Result<Vec<u8>, FetchError> {
    let mut bytes = Vec::new();
    while bytes.len() < limit {
        let next = tokio::select! { biased; _ = context.stop.cancelled() => return Err(FetchError::Cancelled), result = response.chunk() => result };
        let Some(chunk) = next.map_err(|error| FetchError::Failed(error.to_string()))? else {
            break;
        };
        let chunk = &chunk[..chunk.len().min(limit - bytes.len())];
        charge(context, chunk.len())?;
        bytes.extend_from_slice(chunk);
    }
    Ok(bytes)
}
/// Reserves bytes in the project budget; exhausting it stops the whole run.
fn charge(context: &Context, count: usize) -> std::result::Result<(), FetchError> {
    if context
        .used
        .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
            used.checked_add(count as u64).filter(|total| *total <= context.config.max_total_bytes)
        })
        .is_err()
    {
        context.limited.store(true, Ordering::Release);
        context.stop.cancel();
        return Err(FetchError::Cancelled);
    }
    Ok(())
}
async fn request(context: &Context, url: &Url) -> std::result::Result<reqwest::Response, FetchError> {
    tokio::select! { biased; _ = context.stop.cancelled() => Err(FetchError::Cancelled),
    response = context.client.get(url.clone()).send() => response.map_err(|error| FetchError::Failed(error.to_string())) }
}
/// Checks robots rules for `url` and returns the origin's Crawl-delay.
async fn robots_allowed(context: &Context, url: &Url) -> std::result::Result<Option<Duration>, FetchError> {
    if !context.config.respect_robots {
        return Ok(None);
    }
    let robots = robots_for(context, url).await?;
    if robots.allows(ROBOTS_AGENT, url) {
        Ok(robots.crawl_delay)
    } else {
        Err(FetchError::Denied("robots.txt 禁止抓取".into()))
    }
}
/// The origin's robots.txt, fetched once per run. Unreachable files deny the
/// origin with the reason (`FetchError::Denied`).
async fn robots_for(context: &Context, url: &Url) -> std::result::Result<Arc<robots::Robots>, FetchError> {
    let origin = url.origin().ascii_serialization();
    let mut cache = tokio::select! { biased; _ = context.stop.cancelled() => return Err(FetchError::Cancelled), lock = context.robots.lock() => lock };
    if !cache.contains_key(&origin) {
        let result = match fetch_robots(context, &origin).await {
            Ok(robots) => Ok(Arc::new(robots)),
            Err(FetchError::Cancelled) => return Err(FetchError::Cancelled),
            Err(FetchError::Failed(error) | FetchError::Denied(error) | FetchError::Missing(error)) => Err(error),
        };
        cache.insert(origin.clone(), result);
    }
    cache[&origin].clone().map_err(FetchError::Denied)
}
/// RFC 9309 §2.3.1: redirects are followed (within the project scope), a
/// 4xx other than 429 means no rules, 5xx/429/network errors mean disallow,
/// and only the first 500 KiB are parsed (§2.5).
async fn fetch_robots(context: &Context, origin: &str) -> std::result::Result<robots::Robots, FetchError> {
    let mut target =
        Url::parse(&format!("{origin}/robots.txt")).map_err(|error| FetchError::Failed(error.to_string()))?;
    for _ in 0..=5 {
        let mut response = match request(context, &target).await {
            Ok(response) => response,
            Err(FetchError::Failed(error)) => return Err(FetchError::Failed(format!("无法检查 robots.txt：{error}"))),
            Err(other) => return Err(other),
        };
        let status = response.status();
        if status.is_redirection() {
            let next = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .and_then(|location| target.join(location).ok())
                .and_then(|url| canonical(url.as_str()).ok())
                .ok_or_else(|| FetchError::Failed("robots.txt 重定向缺少有效 Location，未授权继续".into()))?;
            if !in_scope(&context.config, &context.start, &next) {
                return Err(FetchError::Failed(format!("robots.txt 重定向到允许范围外的 {next}，未授权继续")));
            }
            target = next;
            continue;
        }
        if status.is_success() {
            let bytes = match body_prefix(context, &mut response, robots::PARSE_LIMIT).await {
                Ok(bytes) => bytes,
                Err(FetchError::Failed(error)) => {
                    return Err(FetchError::Failed(format!("无法读取 robots.txt：{error}")));
                }
                Err(other) => return Err(other),
            };
            return Ok(robots::Robots::parse(String::from_utf8_lossy(&bytes).into_owned(), ROBOTS_AGENT));
        }
        if status.is_client_error() && status != StatusCode::TOO_MANY_REQUESTS {
            return Ok(robots::Robots::unavailable());
        }
        return Err(FetchError::Failed(format!("robots.txt 返回 HTTP {status}，未授权继续")));
    }
    // §2.3.1.2: more than five consecutive redirects MAY be treated as unavailable.
    Ok(robots::Robots::unavailable())
}
/// Spaces requests to one origin by its robots Crawl-delay.
async fn pace(context: &Context, url: &Url, delay: Duration) -> std::result::Result<(), FetchError> {
    let origin = url.origin().ascii_serialization();
    let clock = {
        let mut clocks = context.pace.lock().expect("crawl-delay lock poisoned");
        clocks.entry(origin).or_insert_with(|| Arc::new(Mutex::new(tokio::time::Instant::now()))).clone()
    };
    // 只排队等本源的锁。按实际放行时间推进，避免执行器晚唤醒时积压的请求一起发出。
    tokio::select! {
        biased;
        _ = context.stop.cancelled() => Err(FetchError::Cancelled),
        _ = async {
            let mut next = clock.lock().await;
            if *next > tokio::time::Instant::now() {
                tokio::time::sleep_until(*next).await;
            }
            *next = tokio::time::Instant::now() + delay;
        } => Ok(()),
    }
}
/// `sitemap`: the entry is a sitemap, so a page in its place means the site has none.
async fn fetch(context: &Arc<Context>, raw: &str, sitemap: bool) -> std::result::Result<Fetched, FetchError> {
    let mut url = canonical(raw).map_err(FetchError::Failed)?;
    for _ in 0..=context.config.max_redirects {
        if !allowed(context, &url) {
            return Err(FetchError::Denied("URL 超出允许域或被排除规则过滤".into()));
        }
        if let Some(delay) = robots_allowed(context, &url).await? {
            pace(context, &url, delay).await?;
        }
        let mut response = request(context, &url).await?;
        if response.status().is_redirection() {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| FetchError::Failed("重定向缺少有效 Location".into()))?;
            url = url.join(location).map_err(|error| FetchError::Failed(error.to_string()))?;
            url = canonical(url.as_str()).map_err(FetchError::Failed)?;
            continue;
        }
        if matches!(response.status(), StatusCode::NOT_FOUND | StatusCode::GONE) {
            return Err(FetchError::Missing(format!("HTTP {}", response.status())));
        }
        if !response.status().is_success() {
            return Err(FetchError::Failed(format!("HTTP {}", response.status())));
        }
        let raw_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("application/octet-stream");
        let charset = text_encoding::header_charset(raw_type);
        let content_type = raw_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
        // Sites without the sitemap often answer with a page instead of a 404:
        // an app shell, or a redirect to the home page.
        if sitemap && is_html(&content_type) {
            return Err(FetchError::Missing("返回的是 HTML 页面".into()));
        }
        if context.config.render.enabled
            && is_html(&content_type)
            && (context.config.render.every_html_page || raw == context.config.start_url)
        {
            // The browser loads the page itself; only its DOM is stored and
            // billed, so the static body is not read.
            drop(response);
            let rendered = renderer::render(context, &url).await?;
            charge(context, rendered.len())?;
            return Ok(Fetched {
                source: PageSource::BrowserRendered,
                url,
                content_type: "text/html".into(),
                charset: Some("UTF-8".into()),
                body: rendered,
            });
        }
        let bytes = body(context, &mut response, context.config.max_file_bytes).await?;
        return Ok(Fetched { source: PageSource::Network, url, content_type, charset, body: bytes });
    }
    Err(FetchError::Failed(format!("重定向超过 {} 次", context.config.max_redirects)))
}

#[cfg(test)]
impl Context {
    fn for_test(start: Url) -> Self {
        let config = crate::GrabberConfig { start_url: start.to_string(), ..Default::default() };
        Self {
            config,
            start,
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            stop: CancellationToken::new(),
            used: Default::default(),
            rendered_used: Default::default(),
            limited: Default::default(),
            robots: Default::default(),
            pace: Default::default(),
            renders: tokio::sync::Semaphore::new(renderer::MAX_RENDERS),
            profiles: std::env::temp_dir(),
            tunnel: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn project_lock_ends_with_the_operation_even_with_a_shared_descriptor() {
        let dir = tempfile::tempdir().unwrap();
        let guard = project_lock(dir.path()).unwrap();
        // 模拟并发创建的子进程尚未关闭继承的描述符。
        let inherited = guard.0.try_clone().unwrap();
        assert!(project_lock(dir.path()).is_err());
        drop(guard);
        let next = project_lock(dir.path()).unwrap();
        drop(inherited);
        assert!(project_lock(dir.path()).is_err());
        drop(next);
    }

    #[tokio::test(start_paused = true)]
    async fn delayed_wake_does_not_compress_the_crawl_delay() {
        let context = Context::for_test(Url::parse("https://example.test/").unwrap());
        let delay = Duration::from_secs(1);
        let wait = || pace(&context, &context.start, delay);
        assert!(wait().await.is_ok());
        let released = || async {
            assert!(wait().await.is_ok());
            tokio::time::Instant::now()
        };
        // 等两个请求都在排队后跨过多个间隔，模拟执行器迟迟没能唤醒它们。
        let (first, second, ()) = tokio::join!(biased; released(), released(), tokio::time::advance(delay * 3));
        assert!(second >= first + delay);
    }

    #[tokio::test(start_paused = true)]
    async fn crawl_delay_is_per_origin_and_all_waiters_can_cancel() {
        let context = Context::for_test(Url::parse("https://example.test/").unwrap());
        let delay = Duration::from_secs(1);
        let wait = || pace(&context, &context.start, delay);
        assert!(wait().await.is_ok());
        let now = tokio::time::Instant::now();
        let (first, second, ()) = tokio::join!(biased; wait(), wait(), async {
            let other = Url::parse("https://other.test/").unwrap();
            assert!(pace(&context, &other, delay).await.is_ok());
            context.stop.cancel();
        });
        assert!(matches!(first, Err(FetchError::Cancelled)));
        assert!(matches!(second, Err(FetchError::Cancelled)));
        assert_eq!(tokio::time::Instant::now(), now);
    }
}
