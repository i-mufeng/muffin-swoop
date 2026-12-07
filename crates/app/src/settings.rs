//! 应用设置：存在 SQLite 的 settings 键值表里，启动时读、变更时写。

use std::num::NonZeroU16;
use std::path::PathBuf;

use swoop_core::Store;

use crate::aria2_rpc::DEFAULT_PORT as DEFAULT_ARIA2_RPC_PORT;
use crate::bridge::{BridgeMode, DEFAULT_PORT};
use crate::notifications::{NotificationSettings, NotificationTiming};
use crate::theme::Mode;
use crate::ui::download_card::ProgressPopup;
use crate::ui::progress::ProgressStyle;

#[derive(Clone)]
pub struct AppSettings {
    pub theme: Mode,
    pub default_dir: PathBuf,
    pub progress_style: ProgressStyle,
    /// 监听剪贴板里的新链接并弹吐司
    pub clipboard_watch: bool,
    /// 启动时自动继续上次未完成的任务
    pub auto_resume: bool,
    pub speed_limit_on: bool,
    pub speed_limit_mbps: f64,
    /// 浏览器集成：本地 HTTP 服务开关、端口、接收方式
    pub bridge_enabled: bool,
    pub bridge_port: u16,
    pub bridge_mode: BridgeMode,
    pub aria2_rpc_enabled: bool,
    pub aria2_rpc_port: u16,
    pub aria2_rpc_secret: String,
    /// 关闭窗口后驻留菜单栏继续下载（无托盘的平台上忽略）
    pub close_to_tray: bool,
    /// 菜单栏图标旁显示总速度（仅 macOS）
    pub tray_speed: bool,
    pub notifications: NotificationSettings,
    /// 新建或继续任务时采用的最大连接数。
    pub connections: usize,
    pub batch_limit: usize,
    /// 单个下载开始时的进度提示：右下角卡片、居中进度窗口或不提示
    pub progress_popup: ProgressPopup,
}

pub fn default_download_dir() -> PathBuf {
    dirs::download_dir().or_else(|| dirs::home_dir().map(|h| h.join("Downloads"))).unwrap_or_else(|| PathBuf::from("."))
}

pub(crate) fn parse_aria2_rpc_port(value: &str) -> Option<u16> {
    value.trim().parse::<NonZeroU16>().ok().map(NonZeroU16::get)
}

impl AppSettings {
    pub fn load(store: &Store, fallback_dir: PathBuf) -> Self {
        let get = |k: &str| store.get_setting(k).ok().flatten();
        let flag = |k: &str, default: bool| get(k).map(|v| v == "1").unwrap_or(default);
        Self {
            theme: get("theme").and_then(|v| Mode::parse(&v)).unwrap_or(Mode::Dark),
            // 旧版可能存下空串、相对路径或未展开的 `~`：静默下载会落到进程工作目录，换回默认下载目录
            default_dir: get("default_dir")
                .and_then(|dir| crate::ui::add_dialog::download_dir(&dir).ok())
                .unwrap_or(fallback_dir),
            progress_style: get("progress_style").and_then(|v| ProgressStyle::parse(&v)).unwrap_or_default(),
            clipboard_watch: flag("clipboard_watch", true),
            auto_resume: flag("auto_resume", true),
            speed_limit_on: flag("speed_limit_on", false),
            speed_limit_mbps: get("speed_limit_mbps").and_then(|v| v.parse().ok()).unwrap_or(5.0),
            bridge_enabled: flag("bridge_enabled", true),
            bridge_port: get("bridge_port").and_then(|v| v.parse().ok()).unwrap_or(DEFAULT_PORT),
            bridge_mode: get("bridge_mode").and_then(|v| BridgeMode::parse(&v)).unwrap_or_default(),
            aria2_rpc_enabled: flag("aria2_rpc_enabled", false),
            aria2_rpc_port: get("aria2_rpc_port")
                .and_then(|v| parse_aria2_rpc_port(&v))
                .unwrap_or(DEFAULT_ARIA2_RPC_PORT),
            aria2_rpc_secret: get("aria2_rpc_secret").unwrap_or_default(),
            close_to_tray: flag("close_to_tray", true),
            tray_speed: flag("tray_speed", true),
            notifications: NotificationSettings {
                on_complete: flag("notify_complete", true),
                on_failure: flag("notify_failure", true),
                sound: flag("notification_sound", false),
                timing: get("notification_timing").and_then(|v| NotificationTiming::parse(&v)).unwrap_or_default(),
            },
            connections: get("connections")
                .and_then(|v| v.parse().ok())
                .filter(|n| (1..=swoop_core::MAX_CONNECTIONS).contains(n))
                .unwrap_or(swoop_core::Config::default().connections),
            batch_limit: get("batch_limit")
                .and_then(|v| v.parse().ok())
                .filter(|n| (1..=crate::batch::MAX_BATCH_LIMIT).contains(n))
                .unwrap_or(crate::batch::DEFAULT_BATCH_LIMIT),
            // 旧版只有「进度窗口」开关：关着的保持不提示，开着的换成新的默认（右下角卡片）
            progress_popup: get("progress_popup").and_then(|v| ProgressPopup::parse(&v)).unwrap_or_else(|| {
                if flag("progress_window", true) { ProgressPopup::default() } else { ProgressPopup::Off }
            }),
        }
    }

    pub fn save(&self, store: &Store) -> swoop_core::Result<()> {
        let pairs = [
            ("theme", self.theme.as_str().into()),
            ("default_dir", self.default_dir.display().to_string()),
            ("progress_style", self.progress_style.as_str().into()),
            ("clipboard_watch", flag_str(self.clipboard_watch)),
            ("auto_resume", flag_str(self.auto_resume)),
            ("speed_limit_on", flag_str(self.speed_limit_on)),
            ("speed_limit_mbps", format!("{:.2}", self.speed_limit_mbps)),
            ("bridge_enabled", flag_str(self.bridge_enabled)),
            ("bridge_port", self.bridge_port.to_string()),
            ("bridge_mode", self.bridge_mode.as_str().into()),
            ("aria2_rpc_enabled", flag_str(self.aria2_rpc_enabled)),
            ("aria2_rpc_port", self.aria2_rpc_port.to_string()),
            ("aria2_rpc_secret", self.aria2_rpc_secret.clone()),
            ("close_to_tray", flag_str(self.close_to_tray)),
            ("tray_speed", flag_str(self.tray_speed)),
            ("notify_complete", flag_str(self.notifications.on_complete)),
            ("notify_failure", flag_str(self.notifications.on_failure)),
            ("notification_timing", self.notifications.timing.as_str().into()),
            ("notification_sound", flag_str(self.notifications.sound)),
            ("connections", self.connections.to_string()),
            ("batch_limit", self.batch_limit.to_string()),
            ("progress_popup", self.progress_popup.as_str().into()),
        ];
        store.set_settings(&pairs)
    }
}

fn flag_str(b: bool) -> String {
    if b { "1" } else { "0" }.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notifications::{NotificationSettings, NotificationTiming};

    #[test]
    fn aria2_rpc_defaults_to_disabled_and_rejects_invalid_stored_ports() {
        let store = Store::in_memory().unwrap();
        let base = AppSettings::load(&store, PathBuf::from("downloads"));
        assert!(!base.aria2_rpc_enabled);
        assert_eq!(base.aria2_rpc_port, 16800);
        assert!(base.aria2_rpc_secret.is_empty());

        for invalid in ["0", "-1", "65536", "invalid"] {
            store.set_setting("aria2_rpc_port", invalid).unwrap();
            assert_eq!(AppSettings::load(&store, PathBuf::from("downloads")).aria2_rpc_port, 16800);
        }
    }

    #[test]
    fn aria2_rpc_preferences_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.db");
        let store = Store::open(&path).unwrap();
        let mut settings = AppSettings::load(&store, dir.path().into());
        settings.aria2_rpc_enabled = true;
        settings.aria2_rpc_port = 65535;
        settings.aria2_rpc_secret = " rpc:secret ".into();
        settings.save(&store).unwrap();
        drop(store);

        let reopened = Store::open(&path).unwrap();
        let restored = AppSettings::load(&reopened, PathBuf::from("unused"));
        assert!(restored.aria2_rpc_enabled);
        assert_eq!(restored.aria2_rpc_port, 65535);
        assert_eq!(restored.aria2_rpc_secret, " rpc:secret ");
    }

    #[test]
    fn old_settings_receive_notification_and_connection_defaults() {
        let store = Store::in_memory().unwrap();
        let settings = AppSettings::load(&store, PathBuf::from("downloads"));
        assert_eq!(settings.notifications, NotificationSettings::default());
        assert_eq!(settings.connections, 8);
    }

    #[test]
    fn notification_preferences_and_connections_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.db");
        let store = Store::open(&path).unwrap();
        let mut settings = AppSettings::load(&store, dir.path().into());
        settings.notifications.on_complete = false;
        settings.notifications.on_failure = true;
        settings.notifications.timing = NotificationTiming::Always;
        settings.notifications.sound = true;
        settings.connections = 3;
        settings.save(&store).unwrap();
        drop(store);
        let reopened = Store::open(&path).unwrap();
        let restored = AppSettings::load(&reopened, PathBuf::from("unused"));
        assert_eq!(restored.notifications, settings.notifications);
        assert_eq!(restored.connections, 3);
    }

    #[test]
    fn stored_default_dir_must_be_an_absolute_path() {
        let store = Store::in_memory().unwrap();
        let fallback = std::env::temp_dir().join("swoop-fallback");
        for broken in ["", "   ", "Downloads", r"..\x"] {
            store.set_setting("default_dir", broken).unwrap();
            assert_eq!(AppSettings::load(&store, fallback.clone()).default_dir, fallback, "{broken:?}");
        }
        let home = dirs::home_dir().unwrap();
        store.set_setting("default_dir", "~/Downloads").unwrap();
        assert_eq!(AppSettings::load(&store, fallback.clone()).default_dir, home.join("Downloads"));
        let kept = std::env::temp_dir().join("kept");
        store.set_setting("default_dir", &format!("  {}  ", kept.display())).unwrap();
        assert_eq!(AppSettings::load(&store, fallback).default_dir, kept);
    }

    #[test]
    fn progress_popup_migrates_from_old_progress_window_switch() {
        let store = Store::in_memory().unwrap();
        assert_eq!(AppSettings::load(&store, PathBuf::from("d")).progress_popup, ProgressPopup::Card);
        store.set_setting("progress_window", "0").unwrap();
        let mut settings = AppSettings::load(&store, PathBuf::from("d"));
        assert_eq!(settings.progress_popup, ProgressPopup::Off, "关掉过进度窗口的保持不提示");
        settings.progress_popup = ProgressPopup::Window;
        settings.save(&store).unwrap();
        assert_eq!(AppSettings::load(&store, PathBuf::from("d")).progress_popup, ProgressPopup::Window);
    }

    #[test]
    fn invalid_connection_counts_and_notification_timing_have_safe_defaults() {
        let store = Store::in_memory().unwrap();
        store.set_setting("notification_timing", "unknown").unwrap();
        for value in ["0", "33", "-1", "broken", "999999999999999999999999"] {
            store.set_setting("connections", value).unwrap();
            let settings = AppSettings::load(&store, PathBuf::from("downloads"));
            assert_eq!(settings.connections, 8);
            assert_eq!(settings.notifications.timing, NotificationTiming::Background);
        }
    }
}
