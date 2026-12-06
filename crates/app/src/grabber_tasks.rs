use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use swoop_core::Store;
use swoop_grabber::{Grabber, GrabberConfig, ProjectSnapshot, UpstreamProxy};
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub enum ProjectAction {
    Create,
    CreateOnly,
    Open,
    Run,
    /// Imports this rendered HTML file for the selected snapshot URL, then runs.
    ImportSnapshot(PathBuf),
}

/// What a native file dialog is choosing.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    ProjectDir,
    OpenProject,
    Browser,
    Snapshot,
}
type PickResult = Result<Option<PathBuf>, String>;

pub struct ProjectOperation {
    pub id: u64,
    pub kind: &'static str,
    pub state: &'static str,
    pub directory: PathBuf,
}

pub struct GrabberTasks {
    pub config: GrabberConfig,
    pub snapshot: Option<ProjectSnapshot>,
    pub recent: Vec<PathBuf>,
    pub error: Option<String>,
    pub domains_text: String,
    pub extensions_text: String,
    pub exclusions_text: String,
    pub snapshot_url: String,
    pub open: bool,
    pub operation: Option<ProjectOperation>,
    next_operation: u64,
    store: Arc<Store>,
    handle: Handle,
    pending: Option<mpsc::Receiver<Result<ProjectSnapshot, String>>>,
    latest: Arc<Mutex<Option<ProjectSnapshot>>>,
    cancel: CancellationToken,
    proxy: UpstreamProxy,
    /// An open file dialog. It runs outside project operations so it never
    /// holds up quitting.
    picker: Option<(Pick, mpsc::Receiver<PickResult>, egui::Context)>,
}

impl GrabberTasks {
    pub fn load(store: Arc<Store>, handle: Handle) -> Self {
        let config: GrabberConfig = store
            .get_setting("grabber_config")
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let mut recent = Vec::new();
        for path in store
            .get_setting("grabber_recent")
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str::<Vec<PathBuf>>(&s).ok())
            .unwrap_or_default()
        {
            let path = plain_path(path);
            if !recent.contains(&path) {
                recent.push(path);
            }
        }
        Self {
            domains_text: config.allowed_domains.join(", "),
            extensions_text: config.resource_extensions.join(", "),
            exclusions_text: config.excluded_url_patterns.join("\n"),
            snapshot_url: config.start_url.clone(),
            config,
            snapshot: None,
            recent,
            error: None,
            open: false,
            operation: None,
            next_operation: 1,
            store,
            handle,
            pending: None,
            latest: Default::default(),
            cancel: CancellationToken::new(),
            proxy: UpstreamProxy::default(),
            picker: None,
        }
    }
    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }
    pub fn picking(&self) -> bool {
        self.picker.is_some()
    }
    /// Follows the application's proxy settings. Proxy credentials kept in the
    /// system vault are not passed on, so a proxy that requires them answers 407.
    pub fn update_network(&mut self, policy: &swoop_core::NetworkPolicy) {
        self.proxy = match &policy.proxy {
            Some(proxy) => UpstreamProxy::Manual { url: proxy.url.trim().to_owned(), bypass: proxy.bypass.clone() },
            None if policy.use_system_proxy => UpstreamProxy::System,
            None => UpstreamProxy::Direct,
        };
    }
    /// Unloads the current project so a new one can be set up.
    pub fn close_project(&mut self) {
        if !self.busy() {
            self.snapshot = None;
            self.error = None;
        }
    }
    /// Opens a native file dialog; `poll` applies the choice.
    pub fn pick(&mut self, kind: Pick, ctx: &egui::Context) {
        if self.picker.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let repaint = ctx.clone();
        let spawned = std::thread::Builder::new().name("swoop-site-picker".into()).spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())
                .map(|runtime| {
                    let dialog = rfd::AsyncFileDialog::new();
                    let file = match kind {
                        Pick::ProjectDir => runtime.block_on(dialog.set_title(swoop_i18n::tr!("选择项目目录")).pick_folder()),
                        Pick::OpenProject => runtime.block_on(dialog.set_title(swoop_i18n::tr!("打开已有项目")).pick_folder()),
                        Pick::Browser => runtime.block_on(dialog.set_title(swoop_i18n::tr!("选择浏览器")).pick_file()),
                        Pick::Snapshot => runtime.block_on(
                            dialog
                                .set_title(swoop_i18n::tr!("导入已渲染 HTML"))
                                .add_filter(swoop_i18n::tr!("HTML 快照"), &["html", "htm"])
                                .pick_file(),
                        ),
                    };
                    file.map(|file| file.path().to_path_buf())
                });
            let _ = tx.send(result);
            repaint.request_repaint();
        });
        match spawned {
            Ok(_) => self.picker = Some((kind, rx, ctx.clone())),
            Err(error) => self.error = Some(error.to_string()),
        }
    }
    fn poll_picker(&mut self) {
        let Some((kind, rx, ctx)) = &self.picker else {
            return;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err(swoop_i18n::tr!("文件选择中断").into()),
        };
        let (kind, ctx) = (*kind, ctx.clone());
        self.picker = None;
        match result {
            Ok(Some(path)) => match kind {
                Pick::ProjectDir if self.snapshot.is_none() => self.config.output_dir = path,
                Pick::ProjectDir => {}
                Pick::OpenProject => {
                    self.config.output_dir = path;
                    self.start(ProjectAction::Open, &ctx);
                }
                Pick::Browser => self.config.render.executable = browser_executable(path),
                Pick::Snapshot => self.start(ProjectAction::ImportSnapshot(path), &ctx),
            },
            Ok(None) => {}
            Err(error) => self.error = Some(error),
        }
    }
    pub fn stop(&self) {
        self.cancel.cancel();
    }
    pub fn start(&mut self, action: ProjectAction, ctx: &egui::Context) {
        if let Err(error) = self.try_start(action, ctx) {
            self.error = Some(error);
        }
    }
    pub fn try_start(&mut self, action: ProjectAction, ctx: &egui::Context) -> Result<u64, String> {
        if self.busy() {
            return Err(swoop_i18n::tr!("已有项目操作正在运行").into());
        }
        let id = self.next_operation;
        let next = id.checked_add(1).ok_or(swoop_i18n::tr!("项目操作编号已满"))?;
        self.config.allowed_domains = split_list(&self.domains_text);
        self.config.resource_extensions = split_list(&self.extensions_text);
        self.config.excluded_url_patterns =
            self.exclusions_text.lines().map(str::trim).filter(|line| !line.is_empty()).map(str::to_owned).collect();
        let snapshot_url = self.snapshot_url.clone();
        let config = self.config.clone();
        let directory = config.output_dir.clone();
        let proxy = self.proxy.clone();
        let kind = match action {
            ProjectAction::Create => "create-and-run",
            ProjectAction::CreateOnly => "create",
            ProjectAction::Open => "open",
            ProjectAction::Run => "run",
            ProjectAction::ImportSnapshot(_) => "import-dom",
        };
        let keeps_snapshot = matches!(action, ProjectAction::Run | ProjectAction::ImportSnapshot(_));
        let cancel = CancellationToken::new();
        self.cancel = cancel.clone();
        let handle = self.handle.clone();
        let ctx = ctx.clone();
        let latest = self.latest.clone();
        let (tx, rx) = mpsc::channel();
        let spawned = std::thread::Builder::new().name("swoop-site-project".into()).spawn(move || {
            let work = || -> Result<ProjectSnapshot, String> {
                let mut grabber = match action {
                    ProjectAction::Create | ProjectAction::CreateOnly => Grabber::create(config.clone()),
                    ProjectAction::Open | ProjectAction::Run | ProjectAction::ImportSnapshot(_) => Grabber::open(&config.output_dir),
                }.map_err(|e| e.to_string())?;
                grabber.set_proxy(proxy);
                if matches!(action, ProjectAction::Open | ProjectAction::CreateOnly) { return Ok(grabber.snapshot()); }
                if matches!(action, ProjectAction::Run | ProjectAction::ImportSnapshot(_)) { grabber.update_config(config).map_err(|e| e.to_string())?; }
                if let ProjectAction::ImportSnapshot(file) = &action {
                    use std::io::Read;
                    let max = grabber.snapshot().config.max_file_bytes;
                    let mut bytes = Vec::new();
                    std::fs::File::open(file).map_err(|error| error.to_string())?.take(max + 1).read_to_end(&mut bytes).map_err(|error| error.to_string())?;
                    if bytes.len() as u64 > max { return Err(swoop_i18n::tr!("HTML 快照超过单文件上限").into()); }
                    let html = String::from_utf8(bytes).map_err(|_| swoop_i18n::tr!("请导入 UTF-8 编码的 HTML 快照").to_owned())?;
                    grabber.import_rendered_html(&snapshot_url, &html).map_err(|error| error.to_string())?;
                }
                let mut updates = grabber.subscribe();
                *latest.lock().unwrap() = Some(grabber.snapshot());
                handle.block_on(async {
                    let task = grabber.run(cancel);
                    tokio::pin!(task);
                    loop {
                        tokio::select! {
                            result = &mut task => return result.map_err(|e| e.to_string()),
                            changed = updates.changed() => {
                                if changed.is_ok() { *latest.lock().unwrap() = Some(updates.borrow_and_update().clone()); ctx.request_repaint(); }
                            }
                        }
                    }
                })
            };
            let _ = tx.send(work());
            ctx.request_repaint();
        });
        match spawned {
            Ok(_) => {
                self.pending = Some(rx);
                self.error = None;
                self.next_operation = next;
                self.operation = Some(ProjectOperation { id, kind, state: "running", directory });
                if !keeps_snapshot {
                    self.snapshot = None;
                }
                Ok(id)
            }
            Err(error) => Err(error.to_string()),
        }
    }
    pub fn control_status(&self) -> serde_json::Value {
        use serde_json::json;
        let project = self.snapshot.as_ref().map(|s| json!({
            "directory": s.config.output_dir, "status": match s.status {
                swoop_grabber::ProjectStatus::Ready => "ready", swoop_grabber::ProjectStatus::Running => "running",
                swoop_grabber::ProjectStatus::Complete => "complete", swoop_grabber::ProjectStatus::Cancelled => "cancelled",
                swoop_grabber::ProjectStatus::Limited => "limited",
            }, "pages": s.pages.len(), "downloaded": s.downloaded(), "failed": s.failed(),
            "received_bytes": s.received_bytes, "rendered_network_bytes": s.rendered_network_bytes, "revision": s.revision,
            "entry_path": s.entry_path, "mirror_dir": s.mirror_dir,
        }));
        let operation =
            self.operation.as_ref().map(|o| json!({"id":o.id,"kind":o.kind,"status":o.state,"directory":o.directory}));
        json!({"busy":self.busy(),"error":self.error.is_some(),"operation":operation,"project":project})
    }
    pub fn poll(&mut self) {
        self.poll_picker();
        if let Some(snapshot) = self.latest.lock().unwrap().take() {
            self.snapshot = Some(snapshot);
        }
        let result = self.pending.as_ref().and_then(|rx| match rx.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Err(swoop_i18n::tr!("站点抓取线程中断").into())),
        });
        if let Some(result) = result {
            self.pending = None;
            // 完成通知之后后台不再写进度；清掉可能在本帧交错到达的旧 Running 快照。
            self.latest.lock().unwrap().take();
            match result {
                Ok(snapshot) => {
                    self.config = snapshot.config.clone();
                    self.domains_text = self.config.allowed_domains.join(", ");
                    self.extensions_text = self.config.resource_extensions.join(", ");
                    self.exclusions_text = self.config.excluded_url_patterns.join("\n");
                    if !snapshot.pages.iter().any(|page| page.url == self.snapshot_url) {
                        self.snapshot_url = self.config.start_url.clone();
                    }
                    self.recent.retain(|path| path != &self.config.output_dir);
                    self.recent.insert(0, self.config.output_dir.clone());
                    self.recent.truncate(20);
                    self.snapshot = Some(snapshot);
                    let save = || -> Result<(), String> {
                        self.store
                            .set_settings(&[
                                ("grabber_config", serde_json::to_string(&self.config).map_err(|e| e.to_string())?),
                                ("grabber_recent", serde_json::to_string(&self.recent).map_err(|e| e.to_string())?),
                            ])
                            .map_err(|e| e.to_string())
                    };
                    if let Err(error) = save() {
                        self.error = Some(swoop_i18n::trf!("保存项目设置失败：{error}"));
                    }
                }
                Err(error) => {
                    if let Some(snapshot) = &mut self.snapshot {
                        snapshot.status = swoop_grabber::ProjectStatus::Ready;
                    }
                    self.error = Some(error);
                }
            }
            if let Some(operation) = &mut self.operation {
                operation.state = if self.error.is_some() {
                    "failed"
                } else if matches!(operation.kind, "run" | "create-and-run" | "import-dom")
                    && self.snapshot.as_ref().is_some_and(|s| s.status == swoop_grabber::ProjectStatus::Cancelled)
                {
                    "cancelled"
                } else {
                    "succeeded"
                };
            }
        }
    }
}
impl Drop for GrabberTasks {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Recent projects saved before project paths were stored as plain drive
/// paths may carry the `\\?\` prefix.
fn plain_path(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(share) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{share}"));
    }
    match text.strip_prefix(r"\\?\") {
        Some(drive) if drive.as_bytes().get(1) == Some(&b':') => PathBuf::from(drive),
        _ => path,
    }
}

/// The executable inside a macOS application bundle picked as the browser.
fn browser_executable(path: PathBuf) -> PathBuf {
    let bundle = |path: &Path| {
        let name = path.file_stem()?.to_owned();
        (path.extension()? == "app" && path.is_dir()).then(|| path.join("Contents/MacOS").join(name))
    };
    bundle(&path).unwrap_or(path)
}

fn split_list(text: &str) -> Vec<String> {
    text.split([',', ';', ' ']).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_paths_drop_the_verbatim_prefix() {
        assert_eq!(plain_path(PathBuf::from(r"\\?\C:\Sites\demo")), PathBuf::from(r"C:\Sites\demo"));
        assert_eq!(plain_path(PathBuf::from(r"\\?\UNC\nas\share\demo")), PathBuf::from(r"\\nas\share\demo"));
        assert_eq!(plain_path(PathBuf::from(r"\\?\Volume{0}\demo")), PathBuf::from(r"\\?\Volume{0}\demo"));
        assert_eq!(plain_path(PathBuf::from("/Users/demo/site")), PathBuf::from("/Users/demo/site"));
    }
}
