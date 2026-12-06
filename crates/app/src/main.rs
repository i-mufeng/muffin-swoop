#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod background_memory;
mod batch;
mod brand;
mod bridge;
mod browsers;
mod categories;
mod cli;
mod clipboard;
mod completion;
mod demo;
mod fonts;
mod ftp_settings;
mod grabber_tasks;
mod instance;
mod link_import;
mod list_layout;
mod locale;
mod media_tasks;
mod native_drag;
mod network_settings;
mod notifications;
mod screen;
mod settings;
#[cfg(feature = "screenshot")]
mod shot;
mod startup;
#[cfg(windows)]
mod store_updates;
mod task_transfer;
mod theme;
mod tray;
mod ui;
mod updates;
mod window_state;

use std::sync::{Arc, Mutex};

use swoop_core::{Config, Engine, Store};

use crate::settings::{AppSettings, default_download_dir};

/// 已有实例不响应唤醒时，等它退出并释放实例锁的时间
const EXITING_INSTANCE_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// 发布版在 Windows 上没有控制台，macOS 的应用包也不带终端：启动失败只写日志等于没有任何反应，
/// 必须弹出系统对话框。
fn fail_startup(code: i32, message: &str) -> ! {
    tracing::error!("{message}");
    #[cfg(any(windows, target_os = "macos"))]
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title("Swoop")
        .set_description(message)
        .set_buttons(rfd::MessageButtons::Ok)
        .show();
    std::process::exit(code)
}

fn main() -> eframe::Result {
    let mut args: Vec<_> = std::env::args_os().collect();
    // 登录自启的启动项会带上 --background（见 startup.rs）：开机后直接驻留托盘，不显示主窗口。
    // 先剥离该参数，其余参数仍按 CLI 处理；双击快捷方式等正常启动不受影响。
    let start_hidden = args.iter().skip(1).any(|arg| arg == crate::startup::BACKGROUND_ARG)
        || crate::startup::launched_at_login();
    if start_hidden {
        args.retain(|arg| arg != crate::startup::BACKGROUND_ARG);
    }
    if args.get(1).is_some_and(|arg| arg == "--swoop-install-update") {
        #[cfg(windows)]
        if crate::browsers::is_msix() {
            eprintln!("{}", swoop_i18n::tr!("此版本由 Microsoft Store 管理更新。"));
            std::process::exit(1);
        }
        let result = if args.len() == 5 {
            swoop_updater::run_helper_ready(
                std::path::Path::new(&args[2]),
                &args[3].to_string_lossy(),
                std::path::Path::new(&args[4]),
            )
        } else if args.len() == 4 {
            swoop_updater::run_helper(std::path::Path::new(&args[2]), &args[3].to_string_lossy())
        } else {
            Err(swoop_i18n::tr!("更新安装参数无效").into())
        };
        if let Err(error) = result {
            eprintln!("{error}");
            std::process::exit(1);
        }
        return Ok(());
    }
    if args.len() > 1 {
        cli::attach_parent_console();
        std::process::exit(cli::run(args.into_iter().skip(1)) as i32);
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,wgpu=warn,naga=warn,eframe=warn,egui_wgpu=warn".into()),
        )
        .init();

    // 界面语言存在数据库里；打开数据库之前的失败提示先按 SWOOP_LANG / 系统语言显示。
    swoop_i18n::set_language(cli::preferred_language());
    let data = instance::data_dir();
    let rt = match tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build() {
        Ok(rt) => rt,
        Err(error) => fail_startup(1, &swoop_i18n::trf!("Swoop 无法启动：{error}")),
    };

    let acquire = || {
        instance::InstanceGuard::acquire(&data).unwrap_or_else(|error| {
            fail_startup(1, &swoop_i18n::trf!("Swoop 无法使用数据目录：{error}\n\n{}", data.display()))
        })
    };
    let ownership = match acquire() {
        Some(ownership) => ownership,
        None => {
            // 登录自启只负责确保进程驻留，不能唤醒已在后台的窗口。
            if start_hidden {
                return Ok(());
            }
            let shown = rt.block_on(instance::send(&data, &instance::Command::Show, true));
            if shown.is_ok_and(|result| result.get("ok").and_then(serde_json::Value::as_bool) == Some(true)) {
                return Ok(());
            }
            // 已有实例没有显示窗口，多半正在退出：等它释放锁后由本进程接手，期间不打开数据库。
            let deadline = std::time::Instant::now() + EXITING_INSTANCE_WAIT;
            loop {
                match acquire() {
                    Some(ownership) => break ownership,
                    None if std::time::Instant::now() < deadline => {
                        std::thread::sleep(std::time::Duration::from_millis(200));
                    }
                    None => fail_startup(
                        3,
                        swoop_i18n::tr!("Swoop 已在运行，但没有响应。请稍后再试，或结束已有的 Swoop 进程后重新启动。"),
                    ),
                }
            }
        }
    };
    // Retain ownership until after the runtime and all engine workers are gone.
    let ownership = Arc::new(ownership);

    let db_path = data.join("swoop.db");
    let fresh_install = !db_path.exists();
    let store = match Store::open(&db_path) {
        Ok(s) => Arc::new(s),
        Err(error) => {
            // SQLite 打不开文件时，错误本身已带路径；其余错误（建目录、库损坏）补上路径
            let path = db_path.display().to_string();
            let mut error = error.to_string();
            if !error.contains(&path) {
                error = format!("{error}\n\n{path}");
            }
            fail_startup(1, &swoop_i18n::trf!("Swoop 无法打开数据库：{error}"))
        }
    };
    let settings = AppSettings::load(&store, default_download_dir());
    // 数据库已可用：语言回到默认，由设置决定（见 SwoopApp::new）。
    swoop_i18n::set_language(swoop_i18n::Language::default());
    if fresh_install {
        // 新装：界面语言跟随系统并记下，之后由用户在设置里改，不再随系统变化
        let language = locale::system_language();
        if let Err(e) = store.set_setting("language", language.as_str()) {
            tracing::warn!("保存界面语言失败: {e}");
        }
        swoop_i18n::set_language(language);
    }
    // 环境变量只影响本次运行，不写回设置；要在新装播种默认分类之前应用
    if let Some(lang) = std::env::var("SWOOP_LANG").ok().and_then(|value| swoop_i18n::Language::parse(&value)) {
        swoop_i18n::set_language(lang);
    }
    if fresh_install {
        categories::Categories::init_fresh(&store, &settings.default_dir);
    }

    let config = Config {
        connections: settings.connections,
        speed_limit: if settings.speed_limit_on { ui::format::mbps_to_bps(settings.speed_limit_mbps) } else { 0 },
        ..Config::default()
    };
    let engine = Arc::new(Engine::with_store(rt.handle().clone(), config, store.clone()));
    // 要在恢复历史任务之前设置：自动续传的任务里可能有还没按响应归类的
    engine.set_destination_router(Some(categories::router(store.clone())));
    if let Err(error) = engine.set_network_policy(network_settings::load(&store)) {
        tracing::warn!("网络设置未生效：{error}");
    }
    // 先订阅再自动续传，避免小文件在 GUI 初始化之前完成而丢失提醒。
    let events = engine.subscribe();
    match engine.load(settings.auto_resume) {
        Ok(n) => tracing::info!(count = n, auto_resume = settings.auto_resume, "已恢复历史任务"),
        Err(e) => tracing::warn!("恢复历史任务失败: {e}"),
    }

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Swoop")
        .with_app_id("com.muffin.swoop")
        .with_icon(brand::window_icon())
        .with_inner_size(window_state::DEFAULT_SIZE)
        .with_min_inner_size(window_state::MIN_SIZE);
    if cfg!(target_os = "macos") {
        // 透明标题栏 + 内容延伸到顶部，红绿灯按钮浮在侧栏上方
        viewport = viewport.with_title_shown(false).with_titlebar_shown(false).with_fullsize_content_view(true);
    }
    #[cfg(windows)]
    {
        viewport = viewport.with_drag_and_drop(false);
    }
    if start_hidden {
        viewport = viewport.with_visible(false);
    }

    #[allow(unused_mut)]
    let mut options = eframe::NativeOptions { viewport, ..Default::default() };
    // 下载器的二维界面不需要高性能显卡和吞吐优先的大块显存预分配。
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(setup) = &mut options.wgpu_options.wgpu_setup {
        use eframe::wgpu;
        // Windows 默认枚举 Vulkan + DX12 会同时加载各显卡厂商的两套驱动。
        // 只启用系统原生 DX12；诊断/兼容场景仍可用 WGPU_BACKEND 显式覆盖。
        #[cfg(windows)]
        {
            setup.instance_descriptor.backends = wgpu::Backends::from_env().unwrap_or(wgpu::Backends::DX12);
        }
        setup.power_preference = wgpu::PowerPreference::from_env().unwrap_or(wgpu::PowerPreference::LowPower);
        let descriptor = setup.device_descriptor.clone();
        setup.device_descriptor = Arc::new(move |adapter| wgpu::DeviceDescriptor {
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            ..descriptor(adapter)
        });
    }
    #[cfg(any(windows, feature = "screenshot"))]
    {
        options.renderer = match std::env::var("SWOOP_RENDERER").as_deref() {
            Ok("wgpu") => eframe::Renderer::Wgpu,
            Ok("glow") => eframe::Renderer::Glow,
            _ if cfg!(windows) => eframe::Renderer::Glow,
            _ => options.renderer,
        };
    }
    tracing::info!(renderer = ?options.renderer, "启动桌面渲染器");

    // 只把 handle 交给界面；rt 本身留在 main 栈上，活到窗口关闭
    let handle = rt.handle().clone();
    let control = Arc::new(Mutex::new(None));
    let control_slot = control.clone();
    let instance_for_gui = ownership.clone();
    let result = eframe::run_native(
        "Swoop",
        options,
        Box::new(move |cc| {
            fonts::install(&cc.egui_ctx);
            egui_extras::install_image_loaders(&cc.egui_ctx);
            let app = app::SwoopApp::new(cc, handle.clone(), engine.clone(), store, settings, events, start_hidden);
            *control_slot.lock().unwrap() = Some(instance::ControlServer::start(
                &instance_for_gui,
                engine,
                &handle,
                app.bridge.activation_callback(),
                app.bridge.directory_callback(),
                app.bridge.control_callback(),
            )?);
            Ok(Box::new(app))
        }),
    );
    drop(control.lock().unwrap().take());
    drop(rt);
    drop(ownership);
    // 渲染器或控制服务没能建立：实例锁已释放，再告诉用户。
    if let Err(error) = result {
        fail_startup(1, &swoop_i18n::trf!("Swoop 界面无法启动：{error}"));
    }
    Ok(())
}
