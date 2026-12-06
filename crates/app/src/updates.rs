use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use swoop_core::Store;
use swoop_updater::{Candidate, UpdateConfig};
use tokio_util::sync::CancellationToken;

enum Event {
    #[cfg(windows)]
    StoreChecked(Result<bool, String>),
    Checked(Result<Option<Candidate>, String>),
    Downloaded(Result<PathBuf, String>),
    Prepared(Result<(PathBuf, PathBuf, String), String>),
    Ready(Result<std::process::Child, String>),
}

pub struct Updates {
    pub config: UpdateConfig,
    pub candidate: Option<Candidate>,
    pub archive: Option<PathBuf>,
    pub error: Option<String>,
    pub message: String,
    store_managed: bool,
    pub store_update_available: bool,
    handle: tokio::runtime::Handle,
    store: Arc<Store>,
    receiver: Option<mpsc::Receiver<Event>>,
    cancel: CancellationToken,
    last_attempt: u64,
    installing: bool,
    /// 启动后清理上次更新残留的后台线程；新的下载开始前等它结束，避免删到新文件。
    maintenance: Option<std::thread::JoinHandle<()>>,
}
impl Updates {
    pub fn load(store: Arc<Store>, handle: tokio::runtime::Handle) -> Self {
        #[cfg(windows)]
        let store_managed = crate::browsers::is_msix();
        #[cfg(not(windows))]
        let store_managed = false;
        Self::load_for_channel(store, handle, store_managed)
    }

    fn load_for_channel(store: Arc<Store>, handle: tokio::runtime::Handle, store_managed: bool) -> Self {
        // 只读取自动检查开关；更新源/公钥/通道/间隔一律使用内置官方值，
        // 历史版本存过的自定义配置在加载时清除并规范化存储。
        let automatic_check = !store_managed
            && store
                .get_setting("updates")
                .ok()
                .flatten()
                .and_then(|value| serde_json::from_str::<UpdateConfig>(&value).ok())
                .map(|config| config.automatic_check)
                .unwrap_or(false);
        let config = UpdateConfig { automatic_check, ..UpdateConfig::default() };
        let _ = store.set_setting("updates", &Self::stored_config(automatic_check));
        let last_attempt =
            store.get_setting("update_last_check").ok().flatten().and_then(|value| value.parse().ok()).unwrap_or(0);
        Self {
            store_managed,
            store_update_available: false,
            config,
            candidate: None,
            archive: None,
            error: None,
            message: String::new(),
            handle,
            store,
            receiver: None,
            cancel: CancellationToken::new(),
            last_attempt,
            installing: false,
            maintenance: None,
        }
    }
    /// 启动时调用（已持有实例锁）：报告更新助手上次的结果，并在后台清理已结束更新的
    /// 暂存目录、更新包和旧版备份，同步「已安装的应用」中的版本号。商店版不做站外更新。
    pub fn after_start(&mut self, toasts: &mut crate::ui::toast::Toasts) {
        if self.store_managed {
            return;
        }
        let updates = crate::instance::data_dir().join("updates");
        if let Some(outcome) = swoop_updater::take_outcome(&updates) {
            self.report(outcome, toasts);
        }
        let spawned = std::thread::Builder::new().name("swoop-update-cleanup".into()).spawn(move || {
            let Ok(exe) = std::env::current_exe() else { return };
            #[cfg(windows)]
            if let Some(directory) = exe.parent()
                && let Err(error) = installed_version::sync(installed_version::KEY, directory, env!("CARGO_PKG_VERSION"))
            {
                tracing::warn!("installed version not updated: {error}");
            }
            let mut report = swoop_updater::cleanup(&updates, &exe, env!("CARGO_PKG_VERSION"));
            if !report.errors.is_empty() {
                // 刚退出的更新助手可能还占着自己的副本；稍后再试一次，仍失败就留到下次启动。
                std::thread::sleep(Duration::from_secs(3));
                report = swoop_updater::cleanup(&updates, &exe, env!("CARGO_PKG_VERSION"));
            }
            for path in &report.removed {
                tracing::info!("removed update leftover {}", path.display());
            }
            for error in &report.errors {
                tracing::warn!("update leftover kept: {error}");
            }
        });
        self.maintenance = spawned.ok();
    }
    fn report(&mut self, outcome: swoop_updater::Outcome, toasts: &mut crate::ui::toast::Toasts) {
        if outcome.installed {
            toasts.push_info(swoop_i18n::trf!("已更新到 {}", outcome.version), "");
            return;
        }
        let title = if !outcome.original_restored {
            swoop_i18n::tr!("更新未完成，需要手动恢复").to_owned()
        } else if outcome.version.is_empty() {
            swoop_i18n::tr!("更新未安装").to_owned()
        } else {
            swoop_i18n::trf!("未能更新到 {}", outcome.version)
        };
        let error = outcome.error.unwrap_or_default();
        self.error = Some(format!("{title}：{error}"));
        toasts.push_error(title, error);
    }
    fn finish_maintenance(&mut self) {
        if let Some(handle) = self.maintenance.take() {
            let _ = handle.join();
        }
    }
    pub fn store_managed(&self) -> bool {
        self.store_managed
    }

    pub fn open_store(&mut self, _ctx: &egui::Context) {
        #[cfg(windows)]
        if let Err(error) = crate::store_updates::open() {
            self.error = Some(error);
        }
        #[cfg(not(windows))]
        _ctx.open_url(egui::OpenUrl::new_tab("https://apps.microsoft.com/detail/9P9FNXJXK17N"));
    }
    fn stored_config(automatic_check: bool) -> String {
        serde_json::json!({ "automatic_check": automatic_check }).to_string()
    }
    pub fn busy(&self) -> bool {
        self.receiver.is_some()
    }
    pub fn installing(&self) -> bool {
        self.installing
    }
    pub fn cancel(&self) {
        self.cancel.cancel();
    }
    /// 自动检查开关即时保存；持久化失败时回滚并保留生效值。
    pub fn set_automatic_check(&mut self, enabled: bool) {
        if self.store_managed {
            self.config.automatic_check = false;
            return;
        }
        if self.config.automatic_check == enabled {
            return;
        }
        self.config.automatic_check = enabled;
        if let Err(error) =
            self.store.set_setting("updates", &Self::stored_config(enabled)).map_err(|error| error.to_string())
        {
            self.config.automatic_check = !enabled;
            self.error = Some(error);
            return;
        }
        self.error = None;
        self.message = if enabled {
            swoop_i18n::tr!("已开启自动检查更新").into()
        } else {
            swoop_i18n::tr!("已关闭自动检查更新").into()
        };
    }
    pub fn check(&mut self, ctx: &egui::Context) {
        if self.busy() {
            return;
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        if let Err(error) = self.store.set_setting("update_last_check", &now.to_string()) {
            self.error = Some(error.to_string());
            return;
        }
        self.last_attempt = now;
        self.error = None;
        self.candidate = None;
        self.archive = None;
        self.store_update_available = false;
        self.message = swoop_i18n::tr!("正在检查更新…").into();
        self.cancel = CancellationToken::new();
        let cancel = self.cancel.clone();
        let config = self.config.clone();
        let ctx = ctx.clone();
        let (tx, rx) = mpsc::channel();
        self.receiver = Some(rx);
        #[cfg(windows)]
        if self.store_managed {
            let window = crate::tray::window_handle();
            std::thread::spawn(move || {
                let result = crate::store_updates::check(window, &cancel);
                let _ = tx.send(Event::StoreChecked(result));
                ctx.request_repaint();
            });
            return;
        }
        self.handle.spawn(async move {
            let result = swoop_updater::check(&config, env!("CARGO_PKG_VERSION"), &cancel).await;
            let _ = tx.send(Event::Checked(result));
            ctx.request_repaint();
        });
    }
    pub fn download(&mut self, ctx: &egui::Context) {
        if self.store_managed || self.busy() {
            return;
        }
        let Some(candidate) = self.candidate.clone() else { return };
        self.finish_maintenance();
        // 当前账户改不了安装目录（例如装在 Program Files）时，下载也装不上，直接说明。
        if let Err(error) = std::env::current_exe().map_err(|e| e.to_string()).and_then(|exe| swoop_updater::preflight(&exe))
        {
            self.error = Some(error);
            self.message.clear();
            return;
        }
        self.error = None;
        self.message = swoop_i18n::tr!("正在下载并验证更新…").into();
        self.cancel = CancellationToken::new();
        let cancel = self.cancel.clone();
        let ctx = ctx.clone();
        let (tx, rx) = mpsc::channel();
        self.receiver = Some(rx);
        self.handle.spawn(async move {
            let result =
                swoop_updater::download(&candidate, &crate::instance::data_dir().join("updates"), &cancel).await;
            let _ = tx.send(Event::Downloaded(result));
            ctx.request_repaint();
        });
    }
    pub fn prepare_install(&mut self, ctx: &egui::Context) {
        if self.store_managed || self.busy() {
            return;
        }
        let (Some(candidate), Some(archive)) = (self.candidate.clone(), self.archive.clone()) else { return };
        self.finish_maintenance();
        self.error = None;
        self.installing = true;
        self.message = swoop_i18n::tr!("正在准备更新…").into();
        self.cancel = CancellationToken::new();
        let ctx = ctx.clone();
        let (tx, rx) = mpsc::channel();
        self.receiver = Some(rx);
        std::thread::spawn(move || {
            let result = std::env::current_exe()
                .map_err(|e| e.to_string())
                .and_then(|exe| swoop_updater::prepare(&candidate, &archive, &exe, &crate::instance::data_dir()));
            let _ = tx.send(Event::Prepared(result));
            ctx.request_repaint();
        });
    }
    /// Returns true only after the user-approved installer has started waiting for app exit.
    pub fn poll(&mut self, ctx: &egui::Context, idle: bool, quitting: bool) -> bool {
        let event = self.receiver.as_ref().map(|rx| rx.try_recv());
        match event {
            Some(Ok(event)) => {
                self.receiver = None;
                match event {
                    #[cfg(windows)]
                    Event::StoreChecked(result) => match result {
                        Ok(available) => {
                            self.store_update_available = available;
                            self.message = if available {
                                swoop_i18n::tr!("Microsoft Store 有可用更新")
                            } else {
                                swoop_i18n::tr!("Microsoft Store 暂无可用更新")
                            }
                            .into();
                        }
                        Err(error) => {
                            self.store_update_available = false;
                            self.message.clear();
                            self.error = Some(swoop_i18n::trf!("无法检查商店更新：{error}"));
                        }
                    },
                    Event::Checked(Ok(candidate)) => {
                        self.message = if candidate.is_some() {
                            swoop_i18n::tr!("发现新版本")
                        } else {
                            swoop_i18n::tr!("当前已是最新版本")
                        }
                        .into();
                        self.candidate = candidate;
                    }
                    Event::Downloaded(Ok(path)) => {
                        self.archive = Some(path);
                        self.message = swoop_i18n::tr!("更新包已验证，可安装并重启").into();
                    }
                    Event::Prepared(Ok((plan, helper, token)))
                        if !self.store_managed && idle && !quitting && !self.cancel.is_cancelled() =>
                    {
                        let (tx, rx) = mpsc::channel();
                        self.receiver = Some(rx);
                        let cancel = self.cancel.clone();
                        let ctx = ctx.clone();
                        std::thread::spawn(move || {
                            let result = launch_ready(&plan, &helper, &token, &cancel);
                            if let Err(mpsc::SendError(Event::Ready(Ok(mut child)))) = tx.send(Event::Ready(result)) {
                                let _ = child.kill();
                                let _ = child.wait();
                            }
                            ctx.request_repaint();
                        });
                    }
                    Event::Ready(Ok(mut child))
                        if !self.store_managed && idle && !quitting && !self.cancel.is_cancelled() =>
                    {
                        // The helper has validated its inputs and is waiting on our instance lock.
                        if matches!(child.try_wait(), Ok(None)) {
                            drop(child);
                            self.installing = false;
                            return true;
                        }
                        let (tx, rx) = mpsc::channel();
                        self.receiver = Some(rx);
                        let ctx = ctx.clone();
                        std::thread::spawn(move || {
                            let _ = child.kill();
                            let _ = child.wait();
                            let _ =
                                tx.send(Event::Ready(Err(swoop_i18n::tr!("更新助手已退出，请重新准备安装").into())));
                            ctx.request_repaint();
                        });
                    }
                    Event::Ready(Ok(mut child)) => {
                        // Keep the controller busy until the rejected helper has been reaped.
                        let (tx, rx) = mpsc::channel();
                        self.receiver = Some(rx);
                        let ctx = ctx.clone();
                        std::thread::spawn(move || {
                            let _ = child.kill();
                            let _ = child.wait();
                            let _ = tx.send(Event::Ready(Err(swoop_i18n::tr!("更新已取消").into())));
                            ctx.request_repaint();
                        });
                    }
                    Event::Prepared(Ok(_)) => {
                        self.installing = false;
                        self.error = Some(swoop_i18n::tr!("任务状态已改变，请结束下载后重新点击安装").into())
                    }
                    Event::Checked(Err(error))
                    | Event::Downloaded(Err(error))
                    | Event::Prepared(Err(error))
                    | Event::Ready(Err(error)) => {
                        self.installing = false;
                        self.error = Some(error);
                        self.message.clear();
                    }
                }
            }
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                self.receiver = None;
                self.installing = false;
                self.error = Some(swoop_i18n::tr!("更新操作意外结束").into());
            }
            _ => {}
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        if !quitting
            && !self.store_managed
            && !self.busy()
            && self.config.automatic_check
            && now.saturating_sub(self.last_attempt)
                >= Duration::from_secs(u64::from(self.config.interval_hours) * 3600).as_secs()
        {
            self.check(ctx);
        }
        false
    }
}

fn launch_ready(
    plan: &std::path::Path,
    helper: &std::path::Path,
    token: &str,
    cancel: &CancellationToken,
) -> Result<std::process::Child, String> {
    let log_path = plan.with_file_name("installer.log");
    let ready = plan.with_file_name("helper-ready.json");
    if ready.try_exists().map_err(|e| e.to_string())? {
        return Err(swoop_i18n::tr!("更新助手确认文件已存在，请重新准备安装").into());
    }
    let log = std::fs::OpenOptions::new().write(true).create_new(true).open(&log_path).map_err(|e| e.to_string())?;
    let mut command = std::process::Command::new(helper);
    command
        .arg("--swoop-install-update")
        .arg(plan)
        .arg(token)
        .arg(&ready)
        .stdout(log.try_clone().map_err(|e| e.to_string())?)
        .stderr(log);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    let result = (|| {
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            if cancel.is_cancelled() {
                return Err(swoop_i18n::tr!("更新已取消").into());
            }
            if child.try_wait().map_err(|e| e.to_string())?.is_some() {
                return Err(swoop_i18n::trf!("更新助手启动失败，请查看 {}", log_path.display()));
            }
            if let Ok(bytes) = std::fs::read(&ready)
                && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes)
                && value["token"].as_str() == Some(token)
            {
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                return Err(swoop_i18n::trf!("等待更新助手超时，请查看 {}", log_path.display()));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    })();
    match result {
        Ok(()) => Ok(child),
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(error)
        }
    }
}

/// 自更新只换文件；安装包登记在「已安装的应用」里的版本号由新版本启动后补写。
/// 只处理当前用户安装（HKCU），且登记的安装位置必须就是正在运行的这一份。
#[cfg(windows)]
mod installed_version {
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::*;

    pub const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Swoop";

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(Some(0)).collect()
    }
    fn read(key: &str, name: &str) -> Result<Option<String>, String> {
        let (key, name) = (wide(key), wide(name));
        let mut size = 0;
        let query = |data: *mut u16, size: &mut u32| unsafe {
            RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), data.cast(), size)
        };
        match query(std::ptr::null_mut(), &mut size) {
            ERROR_FILE_NOT_FOUND => return Ok(None),
            ERROR_SUCCESS if size <= 64 * 1024 => {}
            code => return Err(format!("RegGetValueW {code}")),
        }
        let mut data = vec![0_u16; (size as usize).div_ceil(2)];
        match query(data.as_mut_ptr(), &mut size) {
            ERROR_SUCCESS => {}
            code => return Err(format!("RegGetValueW {code}")),
        }
        data.truncate(size as usize / 2);
        while data.last() == Some(&0) {
            data.pop();
        }
        String::from_utf16(&data).map(Some).map_err(|e| e.to_string())
    }
    /// 安装包写入的是带引号的目录；比较时忽略引号、末尾分隔符、`\\?\` 前缀和大小写。
    fn same_directory(registered: &str, directory: &Path) -> bool {
        let normalize = |text: &str| {
            let text = text.trim().trim_matches('"');
            let text = text.strip_prefix(r"\\?\").unwrap_or(text);
            text.trim_end_matches(['\\', '/']).replace('/', "\\").to_lowercase()
        };
        normalize(registered) == normalize(&directory.to_string_lossy())
    }
    /// 返回是否改写了版本号。
    pub fn sync(key: &str, directory: &Path, version: &str) -> Result<bool, String> {
        let Some(location) = read(key, "InstallLocation")? else { return Ok(false) };
        if !same_directory(&location, directory) || read(key, "DisplayVersion")?.as_deref() == Some(version) {
            return Ok(false);
        }
        let (key, name) = (wide(key), wide("DisplayVersion"));
        let value: Vec<u16> = std::ffi::OsStr::new(version).encode_wide().chain(Some(0)).collect();
        let result = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                REG_SZ,
                value.as_ptr().cast(),
                (value.len() * 2) as u32,
            )
        };
        if result != ERROR_SUCCESS {
            return Err(format!("RegSetKeyValueW {result}"));
        }
        Ok(true)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        struct Fixture(String);
        impl Drop for Fixture {
            fn drop(&mut self) {
                unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide(&self.0).as_ptr()) };
            }
        }
        fn put(key: &str, name: &str, value: &str) {
            let data = wide(value);
            let result = unsafe {
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    wide(key).as_ptr(),
                    wide(name).as_ptr(),
                    REG_SZ,
                    data.as_ptr().cast(),
                    (data.len() * 2) as u32,
                )
            };
            assert_eq!(result, ERROR_SUCCESS);
        }

        #[test]
        fn display_version_follows_only_the_registered_installation() {
            // 独立临时键，不碰真实的卸载登记。
            let fixture = Fixture(format!(r"Software\Swoop\UpdateTests\{}", uuid::Uuid::new_v4()));
            let key = fixture.0.as_str();
            let installed = Path::new(r"C:\Users\Someone\AppData\Local\Swoop");
            assert!(!sync(key, installed, "1.2.3").unwrap(), "missing key");

            put(key, "InstallLocation", r#""C:\Users\Someone\AppData\Local\Swoop""#);
            put(key, "DisplayVersion", "1.2.2");
            assert!(!sync(key, Path::new(r"D:\Portable\Swoop"), "1.2.3").unwrap());
            assert_eq!(read(key, "DisplayVersion").unwrap().as_deref(), Some("1.2.2"));

            assert!(sync(key, Path::new(r"\\?\c:\users\someone\appdata\local\swoop\"), "1.2.3").unwrap());
            assert_eq!(read(key, "DisplayVersion").unwrap().as_deref(), Some("1.2.3"));
            assert!(!sync(key, installed, "1.2.3").unwrap(), "already current");
            assert_eq!(read(key, "InstallLocation").unwrap().as_deref(), Some(r#""C:\Users\Someone\AppData\Local\Swoop""#));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::toast::ToastKind;

    #[test]
    fn helper_outcome_becomes_a_toast_and_failures_stay_visible_in_settings() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut updates = Updates::load_for_channel(Arc::new(Store::in_memory().unwrap()), rt.handle().clone(), false);
        let mut toasts = crate::ui::toast::Toasts::default();
        let outcome = |installed, version: &str, error: Option<&str>, original_restored| swoop_updater::Outcome {
            installed,
            version: version.into(),
            error: error.map(str::to_owned),
            original_restored,
        };
        updates.report(outcome(true, "9.9.9", None, true), &mut toasts);
        assert!(toasts.items[0].title.contains("9.9.9") && matches!(toasts.items[0].kind, ToastKind::Info));
        assert!(updates.error.is_none());

        updates.report(outcome(false, "9.9.9", Some("当前账户无法写入安装目录"), true), &mut toasts);
        let toast = &toasts.items[1];
        assert!(matches!(toast.kind, ToastKind::Error) && toast.title.contains("9.9.9"));
        assert_eq!(toast.body, "当前账户无法写入安装目录");
        assert!(updates.error.as_ref().unwrap().contains("当前账户无法写入安装目录"));

        updates.report(outcome(false, "", Some("恢复记录：journal.json"), false), &mut toasts);
        assert_ne!(toasts.items[2].title, toasts.items[1].title);
        assert!(updates.error.as_ref().unwrap().contains("journal.json"));
    }

    #[test]
    fn store_channel_disables_legacy_automatic_checks_and_installation() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let store = Arc::new(Store::in_memory().unwrap());
        store.set_setting("updates", &Updates::stored_config(true)).unwrap();
        let mut updates = Updates::load_for_channel(store.clone(), rt.handle().clone(), true);
        let ctx = egui::Context::default();
        assert!(!updates.config.automatic_check);
        assert_eq!(store.get_setting("updates").unwrap().unwrap(), Updates::stored_config(false));
        updates.set_automatic_check(true);
        assert!(!updates.config.automatic_check);
        // 即使调用方误改开关，poll 的渠道防线仍不发起站外请求。
        updates.config.automatic_check = true;
        assert!(!updates.poll(&ctx, true, false));
        assert!(!updates.busy());
        assert_eq!(updates.last_attempt, 0);
        updates.download(&ctx);
        updates.prepare_install(&ctx);
        assert!(!updates.busy());
        assert!(!updates.installing());
    }

    #[test]
    #[cfg(windows)]
    fn store_results_do_not_create_external_candidates_and_errors_are_not_latest() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut updates = Updates::load_for_channel(Arc::new(Store::in_memory().unwrap()), rt.handle().clone(), true);
        let ctx = egui::Context::default();
        for available in [true, false] {
            let (tx, rx) = mpsc::channel();
            updates.receiver = Some(rx);
            tx.send(Event::StoreChecked(Ok(available))).unwrap();
            assert!(!updates.poll(&ctx, true, false));
            assert_eq!(updates.store_update_available, available);
            assert!(updates.candidate.is_none() && updates.archive.is_none());
        }
        let (tx, rx) = mpsc::channel();
        updates.receiver = Some(rx);
        tx.send(Event::StoreChecked(Err("offline".into()))).unwrap();
        assert!(!updates.poll(&ctx, true, false));
        assert!(updates.error.as_ref().unwrap().contains("offline"));
        assert!(updates.message.is_empty());
    }
    #[test]
    #[cfg(unix)]
    fn helper_must_acknowledge_before_app_exit_and_failed_start_stays_visible() {
        use std::os::unix::fs::PermissionsExt;
        for acknowledges in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let helper = directory.path().join("test-helper");
            let script = if acknowledges {
                "#!/bin/sh\nprintf '{\"token\":\"%s\"}' \"$3\" > \"$4\"\nexec /bin/sleep 20\n"
            } else {
                "#!/bin/sh\nexit 7\n"
            };
            std::fs::write(&helper, script).unwrap();
            std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
            let result =
                launch_ready(&directory.path().join("plan.json"), &helper, "fixture-token", &CancellationToken::new());
            if acknowledges {
                let mut child = result.unwrap();
                assert!(child.try_wait().unwrap().is_none());
                child.kill().unwrap();
                child.wait().unwrap();
            } else {
                assert!(result.is_err());
                assert!(directory.path().join("installer.log").exists());
            }
        }
    }
    #[test]
    #[cfg(windows)]
    fn windows_helper_must_acknowledge_before_app_exit_and_failed_start_stays_visible() {
        for acknowledges in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let helper = directory.path().join("test-helper.cmd");
            // 参数与真实助手相同：--swoop-install-update 计划 token 就绪文件。
            let script = if acknowledges {
                "@echo off\r\n>\"%~4\" echo {\"token\":\"%~3\"}\r\nping -n 20 127.0.0.1 >nul\r\n"
            } else {
                "@exit /b 7\r\n"
            };
            std::fs::write(&helper, script).unwrap();
            let result =
                launch_ready(&directory.path().join("plan.json"), &helper, "fixture-token", &CancellationToken::new());
            if acknowledges {
                let mut child = result.unwrap();
                assert!(child.try_wait().unwrap().is_none());
                child.kill().unwrap();
                child.wait().unwrap();
            } else {
                assert!(result.unwrap_err().contains("installer.log"));
                assert!(directory.path().join("installer.log").exists());
            }
        }
    }
    #[test]
    #[cfg(unix)]
    fn delayed_ready_event_from_an_exited_helper_never_closes_the_app() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut updates = Updates::load(Arc::new(Store::in_memory().unwrap()), rt.handle().clone());
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        child.wait().unwrap();
        let (tx, rx) = mpsc::channel();
        updates.receiver = Some(rx);
        updates.installing = true;
        tx.send(Event::Ready(Ok(child))).unwrap();
        assert!(!updates.poll(&egui::Context::default(), true, false));
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while updates.busy() {
            assert!(std::time::Instant::now() < deadline);
            assert!(!updates.poll(&egui::Context::default(), true, false));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(updates.error.is_some());
        assert!(!updates.installing());
    }
    #[test]
    fn failed_persistence_keeps_active_config_and_never_starts_a_check() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.db");
        let store = Arc::new(Store::open(&path).unwrap());
        let mut updates = Updates::load(store.clone(), rt.handle().clone());
        rusqlite::Connection::open(&path).unwrap().execute_batch(
            "CREATE TRIGGER reject_updates BEFORE INSERT ON settings WHEN NEW.key IN ('updates', 'update_last_check') BEGIN SELECT RAISE(FAIL, 'test update setting failure'); END;"
        ).unwrap();
        updates.set_automatic_check(true);
        assert!(!updates.config.automatic_check);
        assert!(updates.error.is_some());
        updates.check(&egui::Context::default());
        assert!(!updates.busy());
        assert!(updates.error.is_some());
        assert_eq!(updates.last_attempt, 0);
        assert!(!Updates::load(store, rt.handle().clone()).config.automatic_check);
    }

    #[test]
    fn prepared_update_never_launches_after_cancel_new_work_or_quit() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let store = Arc::new(Store::in_memory().unwrap());
        for (idle, quitting, cancelled) in [(false, false, false), (true, true, false), (true, false, true)] {
            let mut updates = Updates::load(store.clone(), rt.handle().clone());
            let (tx, rx) = mpsc::channel();
            updates.receiver = Some(rx);
            if cancelled {
                updates.cancel();
            }
            tx.send(Event::Prepared(Ok((
                PathBuf::from("unused-plan"),
                PathBuf::from("unused-helper"),
                "unused-token".into(),
            ))))
            .unwrap();
            assert!(!updates.poll(&egui::Context::default(), idle, quitting));
            assert!(!updates.busy());
            assert!(updates.error.is_some());
        }
    }
    #[test]
    fn defaults_disable_unconfigured_network_and_toggle_persists() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let store = Arc::new(Store::in_memory().unwrap());
        let mut updates = Updates::load(store.clone(), rt.handle().clone());
        assert!(!updates.config.automatic_check);
        assert_eq!(updates.config.feed_url, swoop_updater::DEFAULT_FEED_URL);
        updates.set_automatic_check(true);
        assert!(Updates::load(store.clone(), rt.handle().clone()).config.automatic_check);
        // 历史版本存过的自定义源/公钥/通道/间隔在加载时清除，只保留开关。
        store
            .set_setting(
                "updates",
                r#"{"feed_url":"https://mirror.example/feed.json","public_key":"aa","channel":"Preview","automatic_check":false,"interval_hours":1}"#,
            )
            .unwrap();
        let migrated = Updates::load(store, rt.handle().clone());
        assert!(!migrated.config.automatic_check);
        assert_eq!(migrated.config.feed_url, swoop_updater::DEFAULT_FEED_URL);
        assert_eq!(migrated.config.public_key, swoop_updater::OFFICIAL_PUBLIC_KEY);
        assert_eq!(migrated.config.interval_hours, 168);
    }
}
