//! 设置窗口控制器：表单与配置互转、快速填写、测试连接、保存后立即生效。

use std::time::Duration;

use chrono::Datelike;

use slint::winit_030::WinitWindowAccessor;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use tokio::sync::oneshot;

use super::{App, Command, post, set_next_window_protected};
use crate::playbook::PlaybookRequest;
use crate::store::{DayUsage, Store};
use crate::{PresetItem, SettingsPage, SettingsWindow, Theme, ToolItem, UsageBar, UsageTile};
use crate::config::{Config, CoordMode, ProviderKind};
use crate::voice::{DEFAULT_SOURCE, VoiceModel};
use crate::llm::SettingsRequest;
use crate::platform::Autostart;
use crate::{llm, platform, playbook, settings_tool};

struct Preset {
    name: &'static str,
    /// 卡片上的副标题、角标、图标字母和颜色
    detail: &'static str,
    badge: &'static str,
    letter: &'static str,
    tint: u32,
    provider: ProviderKind,
    base_url: &'static str,
    model: &'static str,
    vision: bool,
    coord: CoordMode,
    context_window: u64,
}

/// 「快速填写」的选项。第 0 项「自定义」不改动任何字段。
const PRESETS: &[Preset] = &[
    Preset {
        name: "DeepSeek",
        detail: "deepseek-flash",
        badge: "",
        letter: "D",
        tint: 0x4d6bfe,
        provider: ProviderKind::Openai,
        base_url: "https://api.deepseek.com",
        model: "deepseek-flash",
        vision: true,
        coord: CoordMode::Pixel,
        context_window: 1_048_576,
    },
    Preset {
        name: "通义千问",
        detail: "qwen3-vl-plus",
        badge: "",
        letter: "Q",
        tint: 0x7c4dff,
        provider: ProviderKind::Openai,
        base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1",
        model: "qwen3-vl-plus",
        vision: true,
        coord: CoordMode::Norm1000,
        context_window: 262_144,
    },
    Preset {
        name: "Claude",
        detail: "claude-sonnet-5-5",
        // 目前只能测试连接，执行任务还没实现
        badge: "即将支持",
        letter: "C",
        tint: 0xd97757,
        provider: ProviderKind::Anthropic,
        base_url: "https://api.anthropic.com",
        model: "claude-sonnet-5-5",
        vision: true,
        coord: CoordMode::Pixel,
        context_window: 1_000_000,
    },
];

const EFFORTS: [&str; 4] = ["", "low", "high", "max"];
const VOICE_LANGUAGES: [&str; 3] = ["zh", "en", "auto"];

fn provider_index(p: ProviderKind) -> i32 {
    match p {
        ProviderKind::Mock => 0,
        ProviderKind::Openai => 1,
        ProviderKind::Anthropic => 2,
    }
}

fn provider_from_index(i: i32) -> ProviderKind {
    match i {
        0 => ProviderKind::Mock,
        2 => ProviderKind::Anthropic,
        _ => ProviderKind::Openai,
    }
}

impl App {
    pub fn open_settings(&self) {
        if self.settings.borrow().is_none() {
            // 设置窗口里有 API Key，不进截图（在构造时创建底层窗口，此时声明）
            set_next_window_protected(true);
            super::set_next_window_unified_titlebar();
            let created = SettingsWindow::new();
            set_next_window_protected(false);
            match created {
                Ok(w) => {
                    if cfg!(target_os = "macos") {
                        w.set_titlebar_inset(28.0);
                    }
                    wire(&w);
                    *self.settings.borrow_mut() = Some(w);
                }
                Err(e) => {
                    tracing::error!("创建设置窗口失败: {e}");
                    return;
                }
            }
        }
        let settings = self.settings.borrow();
        let w = settings.as_ref().expect("刚刚创建");
        self.fill_settings(w);
        if let Err(e) = w.show() {
            tracing::error!("显示设置窗口失败: {e}");
        }
        // 程序没有 Dock 图标、窗口默认不抢焦点：必须等窗口就绪后主动聚焦，否则会落在当前应用的窗口后面
        super::when_window_ready(w, |win| win.focus_window());
    }

    /// 关闭并销毁设置窗口：不只是隐藏，这样内存能还给系统，窗口里的定时器也会停掉
    fn close_settings(&self) {
        self.stop_hotkey_recording();
        self.voice_status_timer.stop();
        if let Some(w) = self.settings.take() {
            let _ = w.hide();
        }
    }

    /// 调试用：打开后自动点「测试连接」或「保存」，或切到某一页（如 `voice`、`voice:light`）
    pub fn debug_settings(&self, action: &str) {
        if let Some(w) = self.settings.borrow().as_ref() {
            let (page, theme) = action.split_once(':').unwrap_or((action, ""));
            if !theme.is_empty() {
                w.global::<Theme>().set_dark(theme == "dark");
            }
            w.set_page(page_from_name(page).unwrap_or(SettingsPage::Model));
        }
        match action {
            "test" => self.settings_test_connection(),
            "save" => self.settings_save(),
            _ => {}
        }
    }

    /// 打开窗口时：填入当前生效的配置和各种状态
    fn fill_settings(&self, w: &SettingsWindow) {
        let item = |name: &str, detail: &str, badge: &str, letter: &str, tint: u32| PresetItem {
            name: name.into(),
            detail: detail.into(),
            badge: badge.into(),
            letter: letter.into(),
            tint: slint::Color::from_argb_encoded(0xff00_0000 | tint),
        };
        let mut presets = vec![item("自定义", "其他兼容服务", "", "+", 0x7a7a88)];
        presets.extend(PRESETS.iter().map(|p| item(p.name, p.detail, p.badge, p.letter, p.tint)));
        w.set_presets(ModelRc::new(VecModel::from(presets)));

        self.fill_form(w, &self.cfg.borrow());
        self.fill_voice_status(w, None);
        fill_permissions(w);
        w.set_data_dir(self.paths.data_dir.display().to_string().into());

        let autostart = platform::autostart();
        w.set_autostart(autostart == Autostart::On);
        w.set_autostart_available(autostart != Autostart::Unavailable);
        w.set_autostart_hint(
            match autostart {
                Autostart::NeedsApproval => if cfg!(windows) {
                    "被系统关掉了：请在 任务管理器 → 启动应用 中启用 CuePuff"
                } else {
                    "被系统关掉了：请在 系统设置 → 通用 → 登录项 中允许 CuePuff"
                },
                Autostart::Unavailable => "打包成应用后才能设置",
                _ => "登录电脑后自动在菜单栏运行",
            }
            .into(),
        );

        self.fill_toolbox(w);
        fill_usage(w, &self.store);
        w.set_key_hint(if crate::secret::enabled() { if cfg!(windows) { "保存在 Windows 凭据管理器里" } else { "保存在系统钥匙串里" } } else { "" }.into());

        // MCP 页默认选中第一个服务
        let first = self.store.list_mcp_servers().ok().and_then(|s| s.first().map(|s| s.config.name.clone()));
        self.mcp_refresh(w, first.as_deref());

        let playbook = playbook::load_for_edit(&self.paths.playbook_file);
        let text = SharedString::from(playbook.as_deref().unwrap_or_default());
        w.set_playbook_saved(text.clone());
        w.set_playbook_text(text);

        let status = self.agent_config_error.borrow().clone().or(playbook.err());
        set_status(w, status.as_deref().map_or("", |e| e), status.is_none());
        w.set_busy(false);
    }

    /// 把一份配置填进表单（不保存）
    fn fill_form(&self, w: &SettingsWindow, cfg: &Config) {
        let preset = PRESETS
            .iter()
            .position(|p| p.base_url == cfg.llm.base_url && p.model == cfg.llm.model)
            .map_or(0, |i| i as i32 + 1);
        w.set_preset_index(preset);

        w.set_provider_index(provider_index(cfg.llm.provider));
        w.set_base_url(cfg.llm.base_url.clone().into());
        w.set_api_key(cfg.llm.api_key.clone().into());
        w.set_model(cfg.llm.model.clone().into());
        w.set_vision(cfg.llm.vision);
        w.set_coord_index(if cfg.llm.coord_mode == CoordMode::Norm1000 { 1 } else { 0 });
        w.set_effort_index(EFFORTS.iter().position(|e| *e == cfg.llm.reasoning_effort).unwrap_or(0) as i32);
        w.set_context_window(cfg.llm.context_window.to_string().into());
        w.set_max_output_tokens(cfg.llm.max_output_tokens.to_string().into());

        *self.hotkey_draft.borrow_mut() = cfg.hotkey.clone();
        super::hotkey_recorder::show_keys(w, &cfg.hotkey);

        let voice = &cfg.voice;
        w.set_voice_enabled(voice.enabled);
        w.set_voice_model_index(VoiceModel::ALL.iter().position(|m| *m == voice.model).unwrap_or(0) as i32);
        w.set_voice_language_index(VOICE_LANGUAGES.iter().position(|l| *l == voice.language).unwrap_or(0) as i32);
        w.set_voice_source(voice.source.clone().into());
        w.set_voice_idle(voice.idle_minutes.to_string().into());

        w.set_max_steps(cfg.agent.max_steps.to_string().into());
        w.set_compact_percent(((cfg.agent.compact_ratio * 100.0).round() as u32).to_string().into());
        w.set_screenshot_edge(cfg.agent.screenshot_max_edge.to_string().into());
        w.set_settle_ms(cfg.agent.settle_ms.to_string().into());
    }

    /// 语音页的模型状态和麦克风授权
    fn fill_voice_status(&self, w: &SettingsWindow, error: Option<String>) {
        let model = self.cfg.borrow().voice.model;
        let mut progress = -1.0;
        let (text, ok) = if let Some(e) = error {
            (e, false)
        } else if self.voice.is_ready(model) {
            ("已下载".into(), true)
        } else if let Some(percent) = self.voice.download_percent(model) {
            // 下载期间每秒刷新一次，窗口关闭后停止
            self.voice_status_timer.start(slint::TimerMode::SingleShot, Duration::from_secs(1), || {
                post(|app| app.refresh_voice_status(None))
            });
            progress = percent as f32 / 100.0;
            (format!("正在下载 {percent}%"), true)
        } else {
            ("未下载".into(), false)
        };
        w.set_voice_status(text.into());
        w.set_voice_status_ok(ok);
        w.set_voice_progress(progress);
    }

    pub(super) fn refresh_voice_status(&self, error: Option<String>) {
        if let Some(w) = self.settings.borrow().as_ref().filter(|w| w.window().is_visible()) {
            self.fill_voice_status(w, error);
        }
    }

    fn settings_preset_selected(&self, index: i32) {
        let Some(preset) = (index >= 1).then(|| PRESETS.get(index as usize - 1)).flatten() else {
            return;
        };
        let settings = self.settings.borrow();
        let Some(w) = settings.as_ref() else { return };
        let cfg = self.cfg.borrow();
        w.set_provider_index(provider_index(preset.provider));
        w.set_base_url(preset.base_url.into());
        w.set_model(preset.model.into());
        w.set_vision(preset.vision);
        w.set_coord_index(if preset.coord == CoordMode::Norm1000 { 1 } else { 0 });
        w.set_context_window(preset.context_window.to_string().into());
        // 换了服务商就清空 Key，避免把一家的 Key 发给另一家
        let key = if preset.base_url == cfg.llm.base_url { cfg.llm.api_key.clone() } else { String::new() };
        w.set_api_key(key.into());
        set_status(w, "已填入推荐设置，请确认 API Key 后保存", true);
    }

    fn settings_test_connection(&self) {
        let settings = self.settings.borrow();
        let Some(w) = settings.as_ref() else { return };
        let cfg = match form_to_config(w, &self.cfg.borrow()) {
            Ok(c) => c,
            Err(e) => return set_status(w, &e, false),
        };
        w.set_busy(true);
        set_status(w, "正在连接…", true);
        self.runtime.spawn(async move {
            let result = llm::list_models(&cfg.llm).await;
            post(move |app| {
                let settings = app.settings.borrow();
                let Some(w) = settings.as_ref() else { return };
                w.set_busy(false);
                match result {
                    Err(e) => set_status(w, &format!("连接失败：{e:#}"), false),
                    Ok(models) if models.is_empty() || models.contains(&cfg.llm.model) => {
                        set_status(w, &format!("连接成功，模型 {} 可用", cfg.llm.model), true)
                    }
                    Ok(models) => {
                        let list = models.iter().take(8).cloned().collect::<Vec<_>>().join("、");
                        set_status(w, &format!("连接成功，但没有找到模型 {}。可用：{list}", cfg.llm.model), false)
                    }
                }
            });
        });
    }

    fn settings_save(&self) {
        let settings = self.settings.borrow();
        let Some(w) = settings.as_ref() else { return };
        let mut cfg = match form_to_config(w, &self.cfg.borrow()) {
            Ok(c) => c,
            Err(e) => return set_status(w, &e, false),
        };
        self.stop_hotkey_recording();
        cfg.hotkey = self.hotkey_draft.borrow().clone();
        if let Err(e) = cfg.validate() {
            return set_status(w, &e, false);
        }
        if let Err(e) = llm::build(&cfg.llm) {
            return set_status(w, &format!("{e:#}"), false);
        }
        if cfg.hotkey != self.cfg.borrow().hotkey
            && let Some(h) = self.hotkeys.as_ref()
            && let Err(e) = h.apply(&cfg.hotkey)
        {
            return set_status(w, &format!("{e:#}"), false);
        }
        let autostart = platform::autostart();
        if autostart != Autostart::Unavailable
            && w.get_autostart() != (autostart == Autostart::On)
            && let Err(e) = platform::set_autostart(w.get_autostart())
        {
            return set_status(w, &e, false);
        }
        // 没改过就不写，避免覆盖用户在别处改的内容
        let text = w.get_playbook_text();
        if text != w.get_playbook_saved() {
            if let Err(e) = playbook::save(&self.paths.playbook_file, &text) {
                return set_status(w, &e, false);
            }
            w.set_playbook_saved(text);
        }
        if let Err(e) = cfg.save(&self.paths.config_file) {
            return set_status(w, &format!("保存配置文件失败：{e:#}"), false);
        }
        self.voice.set_idle_limit(cfg.voice.idle_limit());
        *self.cfg.borrow_mut() = cfg.clone();
        self.download_voice_model(true);
        self.fill_voice_status(w, None);

        let (tx, rx) = oneshot::channel();
        let _ = self.cmd_tx.send(Command::Reload { cfg: Box::new(cfg), reply: tx });
        w.set_busy(true);
        let waiting = if self.state.borrow().busy { "已保存，将在当前任务结束后生效…" } else { "正在应用…" };
        set_status(w, waiting, true);

        let _ = slint::spawn_local(async move {
            let result = rx.await.unwrap_or_else(|_| Err("Agent 没有响应".into()));
            post(move |app| {
                *app.agent_config_error.borrow_mut() = result.as_ref().err().cloned();
                let settings = app.settings.borrow();
                let Some(w) = settings.as_ref() else { return };
                w.set_busy(false);
                match result {
                    Ok(()) => {
                        set_status(w, "已保存并生效", true);
                        slint::Timer::single_shot(Duration::from_millis(700), || post(|app| app.close_settings()));
                    }
                    Err(e) => set_status(w, &format!("已保存，但应用失败：{e}"), false),
                }
            });
        });
    }

    /// Agent 的 settings 工具。只能打开、读取和填写，保存要用户自己点。
    pub(super) fn settings_request(&self, request: SettingsRequest) -> Result<String, String> {
        match request {
            SettingsRequest::Get => Ok(settings_tool::describe(&self.cfg.borrow())),
            SettingsRequest::Open { page } => {
                let page = page.as_deref().unwrap_or("model");
                self.open_settings_page(page)?;
                Ok("设置窗口已打开。它不会出现在截图里；要填写新值请用 set。".into())
            }
            SettingsRequest::Set { changes } => {
                // 窗口正开着时，在用户已经填的内容上修改，不丢掉还没保存的改动
                let base = match self.visible_settings() {
                    true => self.settings_form()?,
                    false => self.cfg.borrow().clone(),
                };
                let (draft, diff) = settings_tool::apply(&base, &changes)?;
                if diff.is_empty() {
                    return Ok("设置本来就是这样，不需要修改".into());
                }
                let page = changes.keys().next().map_or("model", |k| settings_tool::page_of(k));
                self.open_settings_page(page)?;
                let diff = diff.join("；");
                if let Some(w) = self.settings.borrow().as_ref() {
                    self.fill_form(w, &draft);
                    set_status(w, &format!("已填好：{diff}。确认后点「保存」生效"), true);
                }
                Ok(format!("已在设置窗口填好，还没有保存：{diff}。请告诉用户确认后点「保存」。"))
            }
        }
    }

    /// Agent 的 playbook 工具：查看，或把修改填进「个人手册」页等用户保存
    pub(super) fn playbook_request(&self, request: &PlaybookRequest) -> Result<String, String> {
        // 窗口开着时以编辑框里的内容为准，不丢掉用户还没保存的改动
        let current = match self.settings.borrow().as_ref().filter(|w| w.window().is_visible()) {
            Some(w) => w.get_playbook_text().to_string(),
            None => playbook::load_for_edit(&self.paths.playbook_file)?,
        };
        if request.action == "get" {
            return Ok(if current.trim().is_empty() { "手册还是空的".into() } else { current });
        }
        let draft = playbook::draft(&current, request)?;
        self.open_settings_page("playbook")?;
        if let Some(w) = self.settings.borrow().as_ref() {
            w.set_playbook_text(draft.into());
            set_status(w, "已按你的要求起草，确认后点「保存」生效", true);
        }
        Ok("已在设置窗口的「个人手册」页写好，还没有保存。请告诉用户确认后点「保存」。".into())
    }

    fn fill_toolbox(&self, w: &SettingsWindow) {
        let tools = self.store.saved_tools().unwrap_or_default();
        let items: Vec<ToolItem> = tools
            .into_iter()
            .map(|t| ToolItem { id: t.request.id.into(), name: t.name.into(), detail: t.description.into() })
            .collect();
        w.set_tools(ModelRc::new(VecModel::from(items)));
    }

    fn tool_open(&self, id: &str) {
        let tool = self.store.saved_tools().unwrap_or_default().into_iter().find(|t| t.request.id == id);
        if let Some(t) = tool
            && let Err(e) = self.canvas.render(&t.request, None, true)
            && let Some(w) = self.settings.borrow().as_ref()
        {
            set_status(w, &format!("打开失败：{e}"), false);
        }
    }

    fn tool_delete(&self, id: &str) {
        let settings = self.settings.borrow();
        let Some(w) = settings.as_ref() else { return };
        self.canvas.close(id);
        match self.store.delete_tool(id) {
            Ok(_) => set_status(w, "已删除", true),
            Err(e) => set_status(w, &format!("删除失败：{e:#}"), false),
        }
        self.fill_toolbox(w);
    }

    fn visible_settings(&self) -> bool {
        self.settings.borrow().as_ref().is_some_and(|w| w.window().is_visible())
    }

    fn open_settings_page(&self, page: &str) -> Result<(), String> {
        let page = page_from_name(page).ok_or_else(|| format!("没有名为 {page} 的页面"))?;
        // 已经打开时只切换页面，不重新填表，避免冲掉用户还没保存的改动
        if !self.visible_settings() {
            self.open_settings();
        }
        let settings = self.settings.borrow();
        let w = settings.as_ref().ok_or("打开设置窗口失败")?;
        w.set_page(page);
        super::when_window_ready(w, |win| win.focus_window());
        Ok(())
    }

    /// 设置窗口里当前填写的内容（可能还没保存）
    fn settings_form(&self) -> Result<Config, String> {
        let settings = self.settings.borrow();
        let w = settings.as_ref().ok_or("设置窗口没有打开")?;
        let mut cfg = form_to_config(w, &self.cfg.borrow())?;
        cfg.hotkey = self.hotkey_draft.borrow().clone();
        Ok(cfg)
    }
}

fn page_from_name(name: &str) -> Option<SettingsPage> {
    Some(match name {
        "model" => SettingsPage::Model,
        "hotkey" => SettingsPage::Hotkey,
        "voice" => SettingsPage::Voice,
        "mcp" => SettingsPage::Mcp,
        "playbook" => SettingsPage::Playbook,
        "toolbox" => SettingsPage::Toolbox,
        "usage" => SettingsPage::Usage,
        "permission" => SettingsPage::Permission,
        "advanced" => SettingsPage::Advanced,
        _ => return None,
    })
}

/// 用量页：三个汇总和最近 14 天的柱状图
fn fill_usage(w: &SettingsWindow, store: &Store) {
    const DAYS: i64 = 14;
    let today = chrono::Local::now().date_naive();
    let key = |d: chrono::NaiveDate| d.format("%Y-%m-%d").to_string();
    let first = today - chrono::Duration::days(DAYS - 1);
    let month = today.with_day(1).unwrap_or(today);
    let days = store
        .daily_usage(&key(first.min(month)))
        .inspect_err(|e| tracing::warn!("读取用量失败: {e:#}"))
        .unwrap_or_default();

    let sum = |from: chrono::NaiveDate| {
        let from = key(from);
        days.iter().filter(|d| d.day >= from).fold(DayUsage::default(), |a, d| DayUsage {
            day: String::new(),
            tasks: a.tasks + d.tasks,
            input: a.input + d.input,
            output: a.output + d.output,
            cached: a.cached + d.cached,
        })
    };
    let tile = |title: &str, u: &DayUsage| UsageTile {
        title: title.into(),
        value: compact(u.total()).into(),
        detail: format!("{} 个任务", u.tasks).into(),
    };
    let this_month = sum(month);
    w.set_usage_tiles(ModelRc::new(VecModel::from(vec![
        tile("今天", &sum(today)),
        tile("最近 7 天", &sum(today - chrono::Duration::days(6))),
        tile("本月", &this_month),
    ])));

    let by_day: Vec<(chrono::NaiveDate, DayUsage)> = (0..DAYS)
        .map(|i| {
            let d = first + chrono::Duration::days(i);
            (d, days.iter().find(|u| u.day == key(d)).cloned().unwrap_or_default())
        })
        .collect();
    let top = nice_ceiling(by_day.iter().map(|(_, u)| u.total()).max().unwrap_or(0));
    let bars: Vec<UsageBar> = by_day
        .iter()
        .map(|(d, u)| UsageBar {
            height: u.total() as f32 / top as f32,
            label: d.format("%-m/%-d").to_string().into(),
            tip: format!(
                "{}　共 {} token，{} 个任务\n新输入 {}　缓存 {}　输出 {}",
                d.format("%-m 月 %-d 日"),
                compact(u.total()),
                u.tasks,
                compact(u.input),
                compact(u.cached),
                compact(u.output)
            )
            .into(),
        })
        .collect();
    w.set_usage_bars(ModelRc::new(VecModel::from(bars)));
    w.set_usage_axis(ModelRc::new(VecModel::from(vec![
        SharedString::from(compact(top)),
        compact(top / 2).into(),
        "0".into(),
    ])));
    let prompt = this_month.input + this_month.cached;
    w.set_usage_input(compact(this_month.input).into());
    w.set_usage_cached(compact(this_month.cached).into());
    w.set_usage_output(compact(this_month.output).into());
    w.set_usage_hit(if prompt == 0 { "—".into() } else { format!("{}%", this_month.cached * 100 / prompt).into() });
}

/// 1234 → 1,234；12345 → 1.2 万；3 亿以上用亿
fn compact(n: u64) -> String {
    let short = |v: f64, unit: &str| {
        let s = if v >= 100.0 { format!("{v:.0}") } else { format!("{v:.1}") };
        format!("{} {unit}", s.strip_suffix(".0").unwrap_or(&s))
    };
    match n {
        0..=999 => n.to_string(),
        1_000..=9_999 => format!("{},{:03}", n / 1000, n % 1000),
        10_000..=99_994_999 => short(n as f64 / 1e4, "万"),
        _ => short(n as f64 / 1e8, "亿"),
    }
}

/// 坐标轴上限：不小于 n 的 1、2、4、6、10 × 10^k，一半也是整数
fn nice_ceiling(n: u64) -> u64 {
    let mut unit = 100;
    loop {
        if let Some(v) = [1, 2, 4, 6].iter().map(|m| m * unit).find(|v| *v >= n) {
            return v;
        }
        unit *= 10;
    }
}

fn fill_permissions(w: &SettingsWindow) {
    let (accessibility, screen) = platform::permission_status();
    w.set_accessibility_ok(accessibility);
    w.set_screen_recording_ok(screen);
    w.set_microphone_ok(platform::microphone() == platform::Microphone::Allowed);
}

fn wire(w: &SettingsWindow) {
    super::mcp_settings::wire(w);
    super::hotkey_recorder::wire(w);
    let weak = w.as_weak();
    w.on_refresh_permissions(move || {
        if let Some(w) = weak.upgrade().filter(|w| w.window().is_visible()) {
            fill_permissions(&w);
        }
    });
    let weak = w.as_weak();
    w.on_drag_window(move || {
        if let Some(w) = weak.upgrade() {
            w.window().with_winit_window(|win| win.drag_window().ok());
        }
    });
    w.on_preset_selected(|i| post(move |app| app.settings_preset_selected(i)));
    w.on_test_connection(|| post(|app| app.settings_test_connection()));
    w.on_save(|| post(|app| app.settings_save()));
    w.on_cancel(|| post(|app| app.close_settings()));
    w.window().on_close_requested(|| {
        post(|app| app.close_settings());
        slint::CloseRequestResponse::HideWindow
    });
    w.on_tool_open(|id| post(move |app| app.tool_open(&id)));
    w.on_tool_delete(|id| post(move |app| app.tool_delete(&id)));
    w.on_open_data_dir(|| post(|app| super::open_path(&app.paths.data_dir)));
    w.on_request_microphone(|| {
        // 还没问过用户时系统会弹窗；已经拒绝过就只能去系统设置里改
        if platform::microphone() == platform::Microphone::NotAsked {
            platform::request_microphone();
        } else {
            platform::open_privacy_pane("Privacy_Microphone");
        }
    });
    w.on_open_privacy(|pane| {
        if pane == "Privacy_Accessibility" {
            platform::request_accessibility();
        }
        platform::open_privacy_pane(&pane);
    });
}

pub(super) fn set_status(w: &SettingsWindow, text: &str, ok: bool) {
    w.set_status(text.into());
    w.set_status_ok(ok);
}

/// 表单 → 配置。未在表单中出现的字段沿用当前配置。
fn form_to_config(w: &SettingsWindow, current: &Config) -> Result<Config, String> {
    fn num<T: std::str::FromStr>(text: SharedString, name: &str) -> Result<T, String> {
        text.trim().parse().map_err(|_| format!("「{name}」需要填写数字"))
    }

    let mut cfg = current.clone();
    cfg.llm.provider = provider_from_index(w.get_provider_index());
    cfg.llm.base_url = w.get_base_url().trim().to_string();
    cfg.llm.api_key = w.get_api_key().trim().to_string();
    cfg.llm.model = w.get_model().trim().to_string();
    cfg.llm.vision = w.get_vision();
    cfg.llm.coord_mode = if w.get_coord_index() == 1 { CoordMode::Norm1000 } else { CoordMode::Pixel };
    cfg.llm.reasoning_effort = EFFORTS.get(w.get_effort_index() as usize).unwrap_or(&"").to_string();
    cfg.llm.context_window = num(w.get_context_window(), "上下文窗口")?;
    cfg.llm.max_output_tokens = num(w.get_max_output_tokens(), "单次最大输出")?;

    cfg.voice.enabled = w.get_voice_enabled();
    cfg.voice.model = *VoiceModel::ALL.get(w.get_voice_model_index() as usize).unwrap_or(&VoiceModel::Small);
    cfg.voice.language = VOICE_LANGUAGES.get(w.get_voice_language_index() as usize).unwrap_or(&"zh").to_string();
    let source = w.get_voice_source().trim().trim_end_matches('/').to_string();
    cfg.voice.source = if source.is_empty() { DEFAULT_SOURCE.into() } else { source };

    cfg.voice.idle_minutes = num(w.get_voice_idle(), "闲置多久后释放内存")?;

    cfg.agent.max_steps = num(w.get_max_steps(), "单个任务最多执行")?;
    let percent: f64 = num(w.get_compact_percent(), "自动压缩历史")?;
    cfg.agent.compact_ratio = percent / 100.0;
    cfg.agent.screenshot_max_edge = num(w.get_screenshot_edge(), "截图最长边")?;
    cfg.agent.settle_ms = num(w.get_settle_ms(), "动作后等待")?;
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_read_naturally() {
        for (n, text) in [
            (0, "0"), (999, "999"), (1_234, "1,234"), (10_000, "1 万"), (12_345, "1.2 万"), (3_500_000, "350 万"),
            (99_999_999, "1 亿"), (250_000_000, "2.5 亿"),
        ] {
            assert_eq!(compact(n), text);
        }
        for (n, top) in [(0, 100), (100, 100), (101, 200), (4_100, 6_000), (6_001, 10_000), (1_234_567, 2_000_000)] {
            assert_eq!(nice_ceiling(n), top, "{n}");
        }
    }
}
