
// Windows 发布版不弹出命令行窗口
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
mod a11y;
mod agent;
mod canvas;
mod computer;
mod config;
mod hotkey;
mod idle;
mod llm;
mod mcp;
mod media;
mod platform;
mod playbook;
mod schedule;
mod secret;
mod settings_tool;
mod store;
mod toolbox;
mod tray;
mod ui;
mod voice;

use std::cell::RefCell;
use std::time::Duration;

use anyhow::Result;
use slint::winit_030::{SlintEvent, winit};
use tokio::sync::mpsc;

use crate::agent::Agent;
use crate::config::{Config, Paths};
use crate::store::Store;

slint::include_modules!();

fn main() -> Result<()> {
    let paths = Paths::resolve()?;
    paths.ensure()?;
    // 两个程序同时运行会抢快捷键、同时写同一段对话，所以只允许一个
    let lock = paths.lock()?;
    // 没拿到锁时不碰日志文件，它属于正在运行的那个程序
    init_logging(lock.is_some().then_some(&paths));
    computer::init_main_thread();
    let Some(_lock) = lock else {
        tracing::warn!("CuePuff 已经在运行，本次启动退出。要用新版本，请先退出正在运行的程序");
        init_backend()?;
        return ui::show_notice_and_exit("CuePuff 已经在运行了，按快捷键就能唤起");
    };
    let cfg = Config::load_or_init(&paths.config_file)?;
    tracing::info!("配置: {}；数据: {}", paths.config_file.display(), paths.data_dir.display());

    let store = Store::open(&paths.db_file, &paths.screenshots_dir)?;
    let (paths_db, paths_shots) = (paths.db_file.clone(), paths.screenshots_dir.clone());
    let agent = Agent::new(cfg.clone(), store, paths.playbook_file.clone())?;

    init_backend()?;

    let runtime = tokio::runtime::Runtime::new()?;
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let agent_config_error = agent.config_error().map(str::to_string);
    let shutdown_tx = cmd_tx.clone();
    runtime.spawn(ui::agent_worker(agent, cmd_rx));

    // 快捷键被占用时不退出，托盘菜单和设置窗口仍可用，可在设置里改
    let hotkeys = match hotkey::Hotkeys::new(|action| ui::post(move |app| app.on_hotkey(action))) {
        Ok(h) => {
            match h.apply(&cfg.hotkey) {
                Ok(()) => tracing::info!("按 {} 唤起，{} 紧急停止", cfg.hotkey.toggle, cfg.hotkey.stop),
                Err(e) => tracing::error!("{e:#}"),
            }
            Some(h)
        }
        Err(e) => {
            tracing::error!("{e:#}");
            None
        }
    };

    // 程序自身的窗口在构造时就会创建底层窗口，此时声明它不进截图
    ui::set_next_window_protected(true);
    let window = AgentWindow::new();
    ui::set_next_window_protected(false);
    let needs_setup = agent_config_error.is_some();
    let voice = voice::Voice::new(paths.models_dir.clone(), cfg.voice.idle_limit(), runtime.handle().clone());
    ui::install(ui::InstallArgs {
        window: window?,
        cmd_tx,
        paths,
        runtime: runtime.handle().clone(),
        cfg: cfg.clone(),
        agent_config_error,
        hotkeys,
        voice,
        store: Store::open(&paths_db, &paths_shots)?,
    });

    // 模型还没配好：启动后直接打开设置窗口
    // 调试：DESK_AGENT_DEBUG_SETTINGS=open / test / save 打开设置窗口，并自动测试连接或保存
    let debug_settings = std::env::var("DESK_AGENT_DEBUG_SETTINGS").ok();
    if needs_setup || debug_settings.is_some() {
        let delay = if needs_setup { 300 } else { 3000 };
        slint::Timer::single_shot(Duration::from_millis(delay), move || {
            ui::post(move |app| {
                app.open_settings();
                app.debug_settings(debug_settings.as_deref().unwrap_or("open"));
            })
        });
    }

    // macOS 要求托盘图标在事件循环启动之后创建
    thread_local! {
        static TRAY: RefCell<Option<tray_icon::TrayIcon>> = const { RefCell::new(None) };
    }
    slint::Timer::single_shot(Duration::ZERO, || {
        match tray::create(|action| ui::post(move |app| app.on_tray(action))) {
            Ok(t) => TRAY.with(|tray| *tray.borrow_mut() = Some(t)),
            Err(e) => tracing::error!("创建托盘图标失败: {e:#}"),
        }
    });

    // 操作电脑需要的系统权限（只提示，不修改系统设置）
    let missing = platform::missing_permissions();
    if !missing.is_empty() {
        let text = format!(
            "操作电脑需要「{}」权限：请在 系统设置 → 隐私与安全性 中允许启动本程序的应用，然后重启本程序",
            missing.join("」「")
        );
        tracing::warn!("{text}");
        slint::Timer::single_shot(Duration::from_millis(500), move || ui::post(move |app| app.notify(&text, false)));
    }

    // 工具设的提醒：安排下一个，关机期间错过的现在补上
    slint::Timer::single_shot(Duration::from_secs(2), || ui::post(|app| app.arrange_reminders()));

    // 首次启动自动下载语音模型
    let quiet = !missing.is_empty() || needs_setup;
    slint::Timer::single_shot(Duration::from_millis(800), move || ui::post(move |app| app.download_voice_model(quiet)));

    // 调试：把 WAV 文件当作麦克风录到的声音，走一遍按住说话的流程
    if let Some(wav) = std::env::var_os("DESK_AGENT_DEBUG_VOICE") {
        slint::Timer::single_shot(Duration::from_millis(1500), move || ui::post(move |app| app.debug_voice(wav.into())));
    }

    if let Ok(instruction) = std::env::var("DESK_AGENT_DEBUG_RUN") {
        slint::Timer::single_shot(Duration::from_secs(1), move || {
            ui::post(move |app| app.debug_run(instruction))
        });
    }

    slint::run_event_loop_until_quit()?;
    ui::release_voice();

    // 退出前断开 MCP 连接，结束本地 MCP 进程（正在执行任务时最多等 3 秒）
    let (tx, rx) = tokio::sync::oneshot::channel();
    if shutdown_tx.send(ui::Command::Shutdown { reply: tx }).is_ok() {
        // 计时器必须在运行时内部创建，所以包一层 async
        let _ = runtime.block_on(async { tokio::time::timeout(Duration::from_secs(3), rx).await });
    }
    runtime.shutdown_timeout(Duration::from_secs(1));
    Ok(())
}

/// 终端启动时输出到终端；双击 .app 启动时没有终端（Windows 发布版始终没有），写到数据目录的 desk-agent.log（每次启动重新开始）
fn init_logging(paths: Option<&Paths>) {
    let level =
        if std::env::var_os("DESK_AGENT_DEBUG_LOG").is_some() { tracing::Level::DEBUG } else { tracing::Level::INFO };
    let builder = tracing_subscriber::fmt().with_target(false).with_max_level(level);
    let file = paths
        .filter(|_| platform::is_bundled() || cfg!(all(windows, not(debug_assertions))))
        .and_then(|p| std::fs::File::create(p.data_dir.join("desk-agent.log")).ok());
    match file {
        Some(f) => builder.with_ansi(false).with_writer(std::sync::Mutex::new(f)).init(),
        None => builder.init(),
    }
    // 崩溃信息也写进日志，否则双击启动时无从排查
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!("程序崩溃: {info}");
        default_hook(info);
    }));
}

/// winit 后端：程序自身的窗口不出现在截图中、显示时不抢焦点；macOS 上不显示 Dock 图标。
///
/// 调试时设置环境变量 `DESK_AGENT_DEBUG_CAPTURE=1` 可让窗口出现在截图中。
fn init_backend() -> Result<()> {
    let protect = std::env::var_os("DESK_AGENT_DEBUG_CAPTURE").is_none();
    #[allow(unused_mut)]
    let mut event_loop = winit::event_loop::EventLoop::<SlintEvent>::with_user_event();
    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
        event_loop.with_activation_policy(ActivationPolicy::Accessory);
        event_loop.with_default_menu(false);
        // 后台助手启动时不抢走当前应用的焦点
        event_loop.with_activate_ignoring_other_apps(false);
    }
    slint::BackendSelector::new()
        .with_winit_event_loop_builder(event_loop)
        .with_winit_window_attributes_hook(move |attrs| {
            // 只有程序自己的界面（输入条、小泡芙、气泡）不进截图；Agent 画出来的界面要能被它看到。
            // 必须在创建窗口时决定，macOS 上创建后再修改不生效。
            let own = ui::take_next_window_protected();
            tracing::debug!("创建窗口：不进截图 = {}", protect && own);
            #[cfg(target_os = "macos")]
            let attrs = {
                use winit::platform::macos::WindowAttributesExtMacOS;
                let unified = ui::take_next_window_unified_titlebar();
                attrs.with_titlebar_transparent(unified).with_title_hidden(unified).with_fullsize_content_view(unified)
            };
            attrs.with_content_protected(protect && own).with_active(false)
        })
        .select()?;
    Ok(())
}
