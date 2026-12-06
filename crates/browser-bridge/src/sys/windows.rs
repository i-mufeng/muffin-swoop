//! Windows 实现：注册表识别 + 按策略安装扩展。

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use winreg::RegKey;
use winreg::enums::*;

use crate::config::{InstallStrategy, exe_from_uninstall, expand};
use crate::install::{self, ExtensionInfo, ExtensionStatus};
use crate::{BridgeError, BrowserDef, DetectedBrowser, InstallOutcome};

// ---- 识别 ----

/// 卸载登记里的一项。
struct UninstallEntry {
    name: String,
    version: Option<String>,
    install_location: Option<String>,
    display_icon: Option<String>,
}

/// 卸载登记、协议注册、已知路径三路任一命中即算识别到；
/// exe 不在已知路径时，再按卸载项的安装目录和 App Paths 定位（这两路不单独作为识别依据）。
pub(crate) fn detect_installed(defs: &[BrowserDef]) -> Vec<DetectedBrowser> {
    let uninstall = collect_uninstall_entries();
    defs.iter()
        .filter_map(|def| {
            let entry = uninstall.iter().find(|entry| def.matches_uninstall_name(&entry.name));
            let protocol_hit = def.protocols.iter().any(|p| protocol_registered(p));
            let mut exe = def.exe_candidates.iter().map(|c| PathBuf::from(expand(c))).find(|p| p.is_file());
            if entry.is_none() && !protocol_hit && exe.is_none() {
                return None;
            }
            if exe.is_none()
                && let Some(exe_name) = def.exe_name.as_deref()
            {
                exe = entry
                    .and_then(|e| {
                        exe_from_uninstall(e.install_location.as_deref(), e.display_icon.as_deref(), exe_name)
                    })
                    .or_else(|| app_path(exe_name));
            }
            Some(DetectedBrowser { def: def.clone(), version: entry.and_then(|e| e.version.clone()), exe })
        })
        .collect()
}

/// 读取 HKLM（64/32 视图）与 HKCU 的卸载登记。
fn collect_uninstall_entries() -> Vec<UninstallEntry> {
    let roots = [
        (HKEY_LOCAL_MACHINE, KEY_READ | KEY_WOW64_64KEY),
        (HKEY_LOCAL_MACHINE, KEY_READ | KEY_WOW64_32KEY),
        (HKEY_CURRENT_USER, KEY_READ),
    ];
    let mut out = Vec::new();
    for (root, flags) in roots {
        let Ok(key) =
            RegKey::predef(root).open_subkey_with_flags(r"Software\Microsoft\Windows\CurrentVersion\Uninstall", flags)
        else {
            continue;
        };
        for name in key.enum_keys().map_while(Result::ok) {
            let Ok(sub) = key.open_subkey_with_flags(&name, flags) else { continue };
            let Ok(display) = sub.get_value::<String, _>("DisplayName") else { continue };
            out.push(UninstallEntry {
                name: display,
                version: sub.get_value::<String, _>("DisplayVersion").ok(),
                install_location: sub.get_value::<String, _>("InstallLocation").ok(),
                display_icon: sub.get_value::<String, _>("DisplayIcon").ok(),
            });
        }
    }
    out
}

/// `App Paths\<exe>` 的默认值是安装器登记的完整路径；HKCU 优先，其次 HKLM 64/32 位视图。
fn app_path(exe_name: &str) -> Option<PathBuf> {
    let key = format!(r"Software\Microsoft\Windows\CurrentVersion\App Paths\{exe_name}");
    [
        (HKEY_CURRENT_USER, KEY_READ),
        (HKEY_LOCAL_MACHINE, KEY_READ | KEY_WOW64_64KEY),
        (HKEY_LOCAL_MACHINE, KEY_READ | KEY_WOW64_32KEY),
    ]
    .into_iter()
    .filter_map(|(root, flags)| RegKey::predef(root).open_subkey_with_flags(&key, flags).ok())
    .filter_map(|k| k.get_value::<String, _>("").ok())
    .map(|value| PathBuf::from(expand(value.trim().trim_matches('"'))))
    .find(|path| path.is_file())
}

fn protocol_registered(protocol: &str) -> bool {
    RegKey::predef(HKEY_CLASSES_ROOT)
        .open_subkey_with_flags(format!("{protocol}\\shell\\open\\command"), KEY_READ)
        .is_ok()
}

/// 注册表根：当前用户或本机。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hive {
    User,
    Machine,
}

impl Hive {
    fn predef(self) -> RegKey {
        RegKey::predef(match self {
            Hive::User => HKEY_CURRENT_USER,
            Hive::Machine => HKEY_LOCAL_MACHINE,
        })
    }

    fn label(self) -> &'static str {
        match self {
            Hive::User => "HKCU",
            Hive::Machine => "HKLM",
        }
    }
}

/// 拒绝访问映射成需要提权的错误，其它保持 I/O 错误。
fn access_error(e: std::io::Error) -> BridgeError {
    if e.kind() == std::io::ErrorKind::PermissionDenied { BridgeError::AccessDenied(e.to_string()) } else { e.into() }
}

/// 清理时逐项记下失败，最后汇总：只要有一项被拒绝访问就报需要管理员权限。
#[derive(Default)]
struct Cleanup {
    denied: bool,
    failures: Vec<String>,
}

impl Cleanup {
    fn record(&mut self, place: String, error: std::io::Error) {
        self.denied |= error.kind() == std::io::ErrorKind::PermissionDenied;
        self.failures.push(format!("{place}：{error}"));
    }

    fn finish(self) -> Result<(), BridgeError> {
        if self.failures.is_empty() {
            return Ok(());
        }
        let joined = self.failures.join("；");
        Err(if self.denied { BridgeError::AccessDenied(joined) } else { BridgeError::Other(joined) })
    }
}

// ---- Chromium 外部扩展注册表 ----

/// Chromium 系读取的外部扩展键（Google 品牌 + Chromium 无品牌内核各写一份）。
fn external_ext_roots() -> &'static [&'static str] {
    &[r"Software\Google\Chrome\Extensions", r"Software\Chromium\Extensions"]
}

/// HKLM 下 Chromium 以 32 位视图读取外部扩展（64 位系统上即 `Software\Wow6432Node\...`），
/// 写入必须落在同一视图；HKCU\Software 不区分视图。
fn machine_view() -> u32 {
    KEY_WOW64_32KEY
}

fn write_external_ext(ext: &ExtensionInfo, hive: Hive, root: &str) -> std::io::Result<()> {
    let path = format!("{root}\\{}", ext.chromium_id);
    let (key, _) = match hive {
        Hive::User => hive.predef().create_subkey(&path)?,
        Hive::Machine => hive.predef().create_subkey_with_flags(&path, KEY_WRITE | machine_view())?,
    };
    key.set_value("path", &ext.crx.to_string_lossy().to_string())?;
    key.set_value("version", &ext.version)?;
    Ok(())
}

/// 删除外部扩展登记。HKLM 两个视图都清：旧版本曾写在 64 位视图。
/// 键不存在不算失败；存在但删不掉（未提权删 HKLM）如实记下。
fn delete_external_ext(id: &str, hive: Hive, root: &str, cleanup: &mut Cleanup) {
    let views: &[u32] = match hive {
        Hive::User => &[0],
        Hive::Machine => &[KEY_WOW64_32KEY, KEY_WOW64_64KEY],
    };
    for &view in views {
        let exists = hive.predef().open_subkey_with_flags(format!("{root}\\{id}"), KEY_READ | view).is_ok();
        if !exists {
            continue;
        }
        let result = hive
            .predef()
            .open_subkey_with_flags(root, KEY_ALL_ACCESS | view)
            .and_then(|parent| parent.delete_subkey_all(id));
        if let Err(e) = result {
            cleanup.record(format!(r"{}\{root}\{id}", hive.label()), e);
        }
    }
}

fn external_ext_registered(ext: &ExtensionInfo, root: &str) -> bool {
    Hive::User.predef().open_subkey(format!("{root}\\{}", ext.chromium_id)).is_ok()
}

// ---- Chromium ExtensionInstallForcelist 策略 ----

/// 策略键根下的 forcelist 子键。
fn forcelist_key(root: &str) -> String {
    format!("{root}\\ExtensionInstallForcelist")
}

/// 从商店页 URL 提取扩展 id（路径最后一段，32 位字母数字）。
fn store_id(url: &str) -> Option<String> {
    let last = url.trim_end_matches('/').rsplit('/').next()?;
    if last.len() == 32 && last.chars().all(|c| c.is_ascii_alphanumeric()) { Some(last.to_string()) } else { None }
}

/// 查询四个视图：HKCU/HKLM × 64/32 位。
fn forcelist_registered(root: &str, id: &str) -> bool {
    let key_path = forcelist_key(root);
    forcelist_views().iter().any(|(hive, view)| {
        hive.predef().open_subkey_with_flags(&key_path, KEY_READ | view).is_ok_and(|key| forcelist_key_has(&key, id))
    })
}

fn forcelist_views() -> [(Hive, u32); 4] {
    [
        (Hive::User, KEY_WOW64_64KEY),
        (Hive::User, KEY_WOW64_32KEY),
        (Hive::Machine, KEY_WOW64_64KEY),
        (Hive::Machine, KEY_WOW64_32KEY),
    ]
}

/// HKCU 策略键也可能受 ACL 限制，失败交给调用方引导；保留其他扩展的条目。
fn write_forcelist(root: &str, id: &str, update_url: &str) -> std::io::Result<()> {
    let key_path = forcelist_key(root);
    let entry = format!("{id};{update_url}");
    let mut last_err = None;
    for (predef, flags) in [
        (HKEY_CURRENT_USER, KEY_QUERY_VALUE | KEY_SET_VALUE),
        (HKEY_CURRENT_USER, KEY_QUERY_VALUE | KEY_SET_VALUE | KEY_WOW64_32KEY),
    ] {
        match RegKey::predef(predef).create_subkey_with_flags(&key_path, flags) {
            Ok((key, _)) => {
                if forcelist_key_has(&key, id) {
                    continue;
                }
                if let Err(e) = append_forcelist(&key, &entry) {
                    last_err = Some(e);
                }
            }
            Err(e) => last_err = Some(e),
        }
    }
    for flags in [KEY_QUERY_VALUE | KEY_SET_VALUE | KEY_WOW64_64KEY, KEY_QUERY_VALUE | KEY_SET_VALUE | KEY_WOW64_32KEY]
    {
        if let Ok((key, _)) = RegKey::predef(HKEY_LOCAL_MACHINE).create_subkey_with_flags(&key_path, flags)
            && !forcelist_key_has(&key, id)
        {
            let _ = append_forcelist(&key, &entry);
        }
    }
    match last_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn append_forcelist(key: &RegKey, entry: &str) -> std::io::Result<()> {
    for name in (1..100).map(|n| n.to_string()) {
        match key.get_raw_value(&name) {
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return key.set_value(&name, &entry),
            // 读取被拒不能当成“空位”，否则会覆盖已有的企业策略。
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("forcelist 条目已满"))
}

/// 列出 forcelist 键里属于该扩展的值名。
fn forcelist_entries(key: &RegKey, id: &str) -> Vec<String> {
    let prefix = format!("{id};");
    key.enum_values()
        .map_while(Result::ok)
        .filter(|(name, _)| key.get_value::<String, _>(name).is_ok_and(|v| v.starts_with(&prefix)))
        .map(|(name, _)| name)
        .collect()
}

fn forcelist_key_has(key: &RegKey, id: &str) -> bool {
    !forcelist_entries(key, id).is_empty()
}

/// 先只读确认有 Swoop 的条目，再以写权限删除：没有条目的视图不需要也不尝试写权限，
/// 有条目却删不掉（未提权删 HKLM / 受限的 HKCU\Software\Policies）如实记下。
fn delete_forcelist(root: &str, id: &str, cleanup: &mut Cleanup) {
    let key_path = forcelist_key(root);
    for (hive, view) in forcelist_views() {
        let Ok(key) = hive.predef().open_subkey_with_flags(&key_path, KEY_READ | view) else { continue };
        let names = forcelist_entries(&key, id);
        if names.is_empty() {
            continue;
        }
        let place = format!(r"{}\{key_path}", hive.label());
        match hive.predef().open_subkey_with_flags(&key_path, KEY_READ | KEY_SET_VALUE | view) {
            Ok(writable) => {
                for name in names {
                    if let Err(e) = writable.delete_value(&name) {
                        cleanup.record(place.clone(), e);
                    }
                }
            }
            Err(e) => cleanup.record(place, e),
        }
    }
}

// ---- Firefox policies.json ----

fn firefox_policies_path(exe: &Path) -> PathBuf {
    exe.parent().unwrap_or(exe).join("distribution").join("policies.json")
}

/// 读取现有 policies.json：文件不存在返回 None；读不出或解析不了一律报错，绝不当作空文件覆盖。
fn read_firefox_policies(path: &Path) -> Result<Option<serde_json::Value>, BridgeError> {
    match std::fs::read(path) {
        Ok(bytes) => install::parse_firefox_policies(&bytes)
            .map(Some)
            .map_err(|e| BridgeError::Other(format!("{} 无法解析，未作修改：{e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(access_error(e)),
    }
}

/// 先写同目录临时文件再替换，中途失败不会留下截断的策略文件。
fn write_firefox_policies(path: &Path, value: &serde_json::Value) -> Result<(), BridgeError> {
    let dir = path.parent().ok_or_else(|| BridgeError::Other(format!("{} 没有上级目录", path.display())))?;
    std::fs::create_dir_all(dir).map_err(access_error)?;
    let text = serde_json::to_string_pretty(value).map_err(|e| BridgeError::Other(e.to_string()))?;
    let temp = dir.join("policies.json.swoop-tmp");
    std::fs::write(&temp, text).map_err(access_error)?;
    std::fs::rename(&temp, path).map_err(|e| {
        let _ = std::fs::remove_file(&temp);
        access_error(e)
    })
}

/// MSIX（商店）版 Firefox 装在 WindowsApps 下，安装目录只读。
fn packaged_install(exe: &Path) -> bool {
    exe.components().any(|part| part.as_os_str().eq_ignore_ascii_case("WindowsApps"))
}

fn write_firefox_policy(exe: &Path, xpi: &Path) -> Result<(), BridgeError> {
    if packaged_install(exe) {
        return Err(BridgeError::Unsupported("商店版 Firefox 的安装目录不可写入策略文件，请使用引导安装".into()));
    }
    let path = firefox_policies_path(exe);
    let existing = read_firefox_policies(&path)?;
    let merged = install::merge_firefox_policy(existing, &xpi.to_string_lossy())
        .map_err(|e| BridgeError::Other(format!("{}：{e}，未作修改", path.display())))?;
    write_firefox_policies(&path, &merged)
}

fn remove_firefox_policy(exe: &Path, xpi: &Path) -> Result<(), BridgeError> {
    let path = firefox_policies_path(exe);
    let Some(existing) = read_firefox_policies(&path)? else {
        return Ok(());
    };
    let (cleaned, changed) = install::remove_firefox_policy(existing, &xpi.to_string_lossy());
    if changed { write_firefox_policies(&path, &cleaned) } else { Ok(()) }
}

fn firefox_policy_registered(exe: &Path, xpi: &Path) -> bool {
    let Ok(Some(existing)) = read_firefox_policies(&firefox_policies_path(exe)) else {
        return false;
    };
    install::firefox_install_list(&existing).is_some_and(|l| l.iter().any(|e| e == &xpi.to_string_lossy().to_string()))
}

// ---- 打开外部程序 ----

/// 用系统关联打开 URL 或路径。直接调 ShellExecuteW：不经过 cmd.exe，
/// 目标里的 `&`、`^`、`%` 不会被再解析，GUI 进程也不会闪出控制台窗口。
/// 设置页在后台线程里调用；ShellExecute 可能经 COM 委托给外壳扩展，所以先在本线程初始化 COM。
fn open_in_default(target: &str) -> std::io::Result<()> {
    use std::ffi::c_void;
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ShellExecuteW(
            hwnd: *mut c_void,
            operation: *const u16,
            file: *const u16,
            parameters: *const u16,
            directory: *const u16,
            show: i32,
        ) -> *mut c_void;
    }
    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoInitializeEx(reserved: *const c_void, coinit: u32) -> i32;
        fn CoUninitialize();
    }
    const SW_SHOWNORMAL: i32 = 1;
    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    const COINIT_DISABLE_OLE1DDE: u32 = 0x4;
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let (operation, file) = (wide("open"), wide(target));
    // S_OK / S_FALSE 都要配对 CoUninitialize；线程已按别的模式初始化（RPC_E_CHANGED_MODE）时沿用现状
    let com = unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) } >= 0;
    let code = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            operation.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    } as isize;
    if com {
        unsafe { CoUninitialize() };
    }
    match code {
        33.. => Ok(()),
        // 这几个返回值与同号的 Win32 错误码含义相同
        2 | 3 | 5 | 8 | 11 => Err(std::io::Error::from_raw_os_error(code as i32)),
        _ => Err(std::io::Error::other(format!("ShellExecute 打开失败（{code}）：{target}"))),
    }
}

/// 资源管理器窗口定位并选中文件。explorer 自己解析 `/select,` 参数，
/// 路径要原样加引号拼在逗号后面，不能让标准库把整个参数再包一层引号（路径含空格时会打开默认文件夹）。
fn reveal_in_explorer(path: &Path) -> std::io::Result<()> {
    Command::new("explorer.exe").raw_arg(format!("/select,\"{}\"", path.display())).spawn().map(|_| ())
}

// ---- 安装 / 卸载 / 引导 / 状态 ----

pub(crate) fn install_extension(browser: &DetectedBrowser, ext: &ExtensionInfo) -> Result<InstallOutcome, BridgeError> {
    run_strategy(browser, ext, browser.def.install, false)
}

pub(crate) fn guide(browser: &DetectedBrowser, ext: &ExtensionInfo) -> Result<InstallOutcome, BridgeError> {
    // 引导安装直接用 fallback（或主策略若是引导类/商店类则用之）。
    // store-force-list 的引导降级是打开商店页（策略被组织接管时兜底）。
    let strategy = match browser.def.install {
        InstallStrategy::GuidedDrag | InstallStrategy::StoreLink => browser.def.install,
        InstallStrategy::StoreForceList => InstallStrategy::StoreLink,
        _ => browser.def.fallback.unwrap_or(InstallStrategy::GuidedDrag),
    };
    run_strategy(browser, ext, strategy, true)
}

fn run_strategy(
    browser: &DetectedBrowser,
    ext: &ExtensionInfo,
    strategy: InstallStrategy,
    guided: bool,
) -> Result<InstallOutcome, BridgeError> {
    match strategy {
        InstallStrategy::ChromiumExternalExt => {
            let mut last_err = None;
            for root in external_ext_roots() {
                if let Err(e) = write_external_ext(ext, Hive::User, root) {
                    last_err = Some(e);
                }
                // HKLM 需要管理员权限；per-user 安装失败属预期，忽略错误。
                let _ = write_external_ext(ext, Hive::Machine, root);
            }
            match last_err {
                Some(e) => Err(e.into()),
                None => Ok(InstallOutcome::Registered),
            }
        }
        InstallStrategy::FirefoxPolicy => {
            let Some(exe) = &browser.exe else {
                return Err(BridgeError::Other(format!("找不到 {} 的安装目录", browser.name())));
            };
            let Some(xpi) = &ext.xpi else {
                return Err(BridgeError::MissingExtension("Firefox 需要 swoop-extension.xpi".into()));
            };
            // 正式版 Firefox 拒绝未签名附加组件：登记了也装不上，还会让浏览器显示“由组织管理”
            if !install::xpi_is_signed(xpi)? {
                return Err(BridgeError::UnsignedXpi(xpi.display().to_string()));
            }
            // Firefox 装在 Program Files 时，distribution\policies.json 需要管理员权限
            write_firefox_policy(exe, xpi)?;
            Ok(InstallOutcome::Registered)
        }
        InstallStrategy::GuidedDrag => {
            let unpacked = ext.crx.parent().unwrap_or(Path::new(".")).join("swoop-extension");
            if browser.def.load_unpacked && !unpacked.join("manifest.json").is_file() {
                return Err(BridgeError::MissingExtension(format!("{} 需要已解压的扩展文件夹", browser.name())));
            }
            let page = browser.def.extensions_page.as_deref().unwrap_or("chrome://extensions/");
            // 优先用浏览器自己的 exe 打开扩展页：about:addons / se:// 这类页面用默认浏览器打开可能是错的
            match &browser.exe {
                Some(exe) => {
                    Command::new(exe).arg(page).spawn().map(|_| ())?;
                }
                None => open_in_default(page)?,
            }
            // 拒绝商店外 CRX 的浏览器给“加载已解压的扩展程序”用的完整目录；其余定位安装包拖拽
            if browser.def.load_unpacked {
                reveal_in_explorer(&unpacked)?;
                return Ok(InstallOutcome::Guided);
            }
            let package = if browser.def.install == InstallStrategy::FirefoxPolicy {
                ext.xpi.as_ref().unwrap_or(&ext.crx)
            } else {
                &ext.crx
            };
            reveal_in_explorer(package)?;
            Ok(InstallOutcome::Guided)
        }
        InstallStrategy::StoreLink => {
            let Some(url) = browser.def.store_url.as_deref() else {
                return Err(BridgeError::Other(format!("{} 未配置商店地址", browser.name())));
            };
            open_in_default(url)?;
            Ok(if guided { InstallOutcome::Guided } else { InstallOutcome::Skipped("store".into()) })
        }
        InstallStrategy::StoreForceList => {
            let missing = |what: &str| BridgeError::Other(format!("{} 未配置{what}", browser.name()));
            let root = browser.def.policy_root.as_deref().ok_or_else(|| missing("策略键"))?;
            let update_url = browser.def.update_url.as_deref().ok_or_else(|| missing("扩展更新地址"))?;
            let id = store_id(browser.def.store_url.as_deref().ok_or_else(|| missing("商店地址"))?)
                .ok_or_else(|| missing("商店扩展 ID"))?;
            // HKCU\Software\Policies 默认 ACL 只给普通用户读取权限，未提权写入会得到“拒绝访问”
            write_forcelist(root, &id, update_url).map_err(access_error)?;
            Ok(InstallOutcome::Registered)
        }
    }
}

/// 移除登记。登记不存在算成功；存在却删不掉时返回错误（需要管理员权限的报 `AccessDenied`），
/// 其它位置仍会尽量清理完。
pub(crate) fn uninstall_extension(browser: &DetectedBrowser, ext: &ExtensionInfo) -> Result<(), BridgeError> {
    match browser.def.install {
        InstallStrategy::ChromiumExternalExt => {
            let mut cleanup = Cleanup::default();
            for root in external_ext_roots() {
                delete_external_ext(&ext.chromium_id, Hive::User, root, &mut cleanup);
                delete_external_ext(&ext.chromium_id, Hive::Machine, root, &mut cleanup);
            }
            cleanup.finish()
        }
        InstallStrategy::FirefoxPolicy => match (&browser.exe, &ext.xpi) {
            (Some(exe), Some(xpi)) => remove_firefox_policy(exe, xpi),
            _ => Ok(()),
        },
        InstallStrategy::StoreForceList => {
            let mut cleanup = Cleanup::default();
            if let (Some(root), Some(id)) =
                (&browser.def.policy_root, browser.def.store_url.as_deref().and_then(store_id))
            {
                delete_forcelist(root, &id, &mut cleanup);
            }
            cleanup.finish()
        }
        InstallStrategy::GuidedDrag | InstallStrategy::StoreLink => Ok(()),
    }
}

pub(crate) fn status(browser: &DetectedBrowser, ext: &ExtensionInfo) -> ExtensionStatus {
    match browser.def.install {
        InstallStrategy::ChromiumExternalExt => {
            if external_ext_roots().iter().any(|root| external_ext_registered(ext, root)) {
                ExtensionStatus::Installed
            } else {
                ExtensionStatus::NotInstalled
            }
        }
        // 未签名的 XPI 即使留在策略里也装不上，不能报“已登记”
        InstallStrategy::FirefoxPolicy => match (&browser.exe, &ext.xpi) {
            (Some(exe), Some(xpi))
                if firefox_policy_registered(exe, xpi) && install::xpi_is_signed(xpi).unwrap_or(false) =>
            {
                ExtensionStatus::Installed
            }
            _ => ExtensionStatus::NotInstalled,
        },
        InstallStrategy::StoreForceList => {
            match (&browser.def.policy_root, browser.def.store_url.as_deref().and_then(store_id)) {
                (Some(root), Some(id)) if forcelist_registered(root, &id) => ExtensionStatus::Installed,
                _ => ExtensionStatus::NotInstalled,
            }
        }
        InstallStrategy::GuidedDrag | InstallStrategy::StoreLink => ExtensionStatus::Unknown,
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    fn test_root(name: &str) -> String {
        format!(r"Software\SwoopTests\{name}-{}", std::process::id())
    }

    fn ext(dir: &Path) -> ExtensionInfo {
        ExtensionInfo {
            chromium_id: "eljhiocjhkdacpekjnhloomccicdedng".into(),
            version: "0.8.2".into(),
            crx: dir.join("swoop-extension.crx"),
            xpi: Some(dir.join("swoop-extension.xpi")),
        }
    }

    #[test]
    fn forcelist_preserves_existing_values_and_requires_read_access() {
        let path = test_root("forcelist");
        let root = RegKey::predef(HKEY_CURRENT_USER);
        let (key, _) = root.create_subkey(&path).unwrap();
        key.set_value("1", &"other-extension;https://example.com/update").unwrap();
        key.set_value("2", &42u32).unwrap();
        append_forcelist(&key, "swoop;https://example.com/update").unwrap();
        assert_eq!(key.get_value::<String, _>("1").unwrap(), "other-extension;https://example.com/update");
        assert_eq!(key.get_value::<u32, _>("2").unwrap(), 42);
        assert_eq!(key.get_value::<String, _>("3").unwrap(), "swoop;https://example.com/update");
        let write_only = root.open_subkey_with_flags(&path, KEY_SET_VALUE).unwrap();
        assert!(append_forcelist(&write_only, "must-not-overwrite").is_err());
        drop(write_only);
        drop(key);
        root.delete_subkey_all(&path).unwrap();
    }

    #[test]
    fn forcelist_cleanup_removes_only_swoop_and_tolerates_missing_keys() {
        let policy_root = test_root("policy");
        let root = RegKey::predef(HKEY_CURRENT_USER);
        let mut cleanup = Cleanup::default();
        delete_forcelist(&policy_root, "swoop", &mut cleanup);
        assert!(cleanup.finish().is_ok(), "没有登记时清理应当成功");

        let (key, _) = root.create_subkey(forcelist_key(&policy_root)).unwrap();
        key.set_value("1", &"other;https://example.com/update").unwrap();
        key.set_value("2", &"swoop;https://example.com/update").unwrap();
        assert!(forcelist_registered(&policy_root, "swoop"));
        let mut cleanup = Cleanup::default();
        delete_forcelist(&policy_root, "swoop", &mut cleanup);
        assert!(cleanup.finish().is_ok());
        assert!(!forcelist_registered(&policy_root, "swoop"));
        assert_eq!(key.get_value::<String, _>("1").unwrap(), "other;https://example.com/update");
        drop(key);
        root.delete_subkey_all(&policy_root).unwrap();
    }

    #[test]
    fn cleanup_reports_permission_denied_as_access_denied() {
        let mut cleanup = Cleanup::default();
        cleanup.record(r"HKLM\Software\X".into(), std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        cleanup.record(r"HKCU\Software\Y".into(), std::io::Error::other("boom"));
        match cleanup.finish() {
            Err(BridgeError::AccessDenied(message)) => {
                assert!(message.contains(r"HKLM\Software\X") && message.contains(r"HKCU\Software\Y"), "{message}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn external_extension_round_trip_in_user_hive() {
        let root = test_root("external");
        let dir = tempfile::tempdir().unwrap();
        let ext = ext(dir.path());
        write_external_ext(&ext, Hive::User, &root).unwrap();
        assert!(external_ext_registered(&ext, &root));
        let mut cleanup = Cleanup::default();
        delete_external_ext(&ext.chromium_id, Hive::User, &root, &mut cleanup);
        assert!(cleanup.finish().is_ok());
        assert!(!external_ext_registered(&ext, &root));
        let mut cleanup = Cleanup::default();
        delete_external_ext(&ext.chromium_id, Hive::User, &root, &mut cleanup);
        assert!(cleanup.finish().is_ok(), "再删一次不存在的登记不算失败");
        let _ = RegKey::predef(HKEY_CURRENT_USER).delete_subkey_all(&root);
    }

    #[test]
    fn firefox_policy_keeps_unparseable_files_and_tolerates_bom() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("firefox.exe");
        let xpi = dir.path().join("swoop-extension.xpi");
        let policies = firefox_policies_path(&exe);
        std::fs::create_dir_all(policies.parent().unwrap()).unwrap();

        // 带 BOM 的企业策略：合并后保留原有项
        std::fs::write(&policies, b"\xEF\xBB\xBF{\"policies\":{\"DisableTelemetry\":true}}").unwrap();
        write_firefox_policy(&exe, &xpi).unwrap();
        let merged: serde_json::Value = serde_json::from_slice(&std::fs::read(&policies).unwrap()).unwrap();
        assert_eq!(merged["policies"]["DisableTelemetry"], true);
        assert!(firefox_policy_registered(&exe, &xpi));
        remove_firefox_policy(&exe, &xpi).unwrap();
        assert!(!firefox_policy_registered(&exe, &xpi));
        let cleaned: serde_json::Value = serde_json::from_slice(&std::fs::read(&policies).unwrap()).unwrap();
        assert_eq!(cleaned["policies"]["DisableTelemetry"], true);

        // 语法错误与意外结构：报错且文件原样保留
        for broken in [&b"{\"policies\": {"[..], b"[1,2]", b"{\"policies\":{\"Extensions\":{\"Install\":\"x\"}}}"] {
            std::fs::write(&policies, broken).unwrap();
            assert!(write_firefox_policy(&exe, &xpi).is_err());
            assert_eq!(std::fs::read(&policies).unwrap(), broken);
        }
        std::fs::write(&policies, b"{\"policies\": {").unwrap();
        assert!(remove_firefox_policy(&exe, &xpi).is_err(), "无法确认条目已移除时如实报错");
        assert!(!dir.path().join("distribution").join("policies.json.swoop-tmp").exists());
    }

    #[test]
    fn store_firefox_install_dir_is_not_written() {
        let exe = Path::new(r"C:\Program Files\WindowsApps\Mozilla.Firefox_1.0_x64__n80bbvh6b1yt2\VFS\firefox.exe");
        assert!(packaged_install(exe));
        assert!(matches!(write_firefox_policy(exe, Path::new("x.xpi")), Err(BridgeError::Unsupported(_))));
        assert!(!packaged_install(Path::new(r"C:\Program Files\Mozilla Firefox\firefox.exe")));
    }

    #[test]
    fn store_id_picks_last_path_segment() {
        assert_eq!(
            store_id("https://microsoftedge.microsoft.com/addons/detail/swoop/ecoapkmgaijhekboiplkojnpefddffkh"),
            Some("ecoapkmgaijhekboiplkojnpefddffkh".to_string())
        );
        assert_eq!(
            store_id("https://example.com/addons/detail/swoop/ecoapkmgaijhekboiplkojnpefddffkh/"),
            store_id("https://example.com/addons/detail/swoop/ecoapkmgaijhekboiplkojnpefddffkh")
        );
        assert_eq!(store_id("https://example.com/"), None);
        assert_eq!(store_id("https://example.com/short"), None);
    }

    #[test]
    fn forcelist_key_appends_subkey() {
        assert_eq!(
            forcelist_key(r"Software\Policies\Microsoft\Edge"),
            r"Software\Policies\Microsoft\Edge\ExtensionInstallForcelist"
        );
    }
}
