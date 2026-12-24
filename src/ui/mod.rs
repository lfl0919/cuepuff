//! 界面控制器：在主线程上管理 4 种界面状态，连接快捷键、托盘与 Agent。

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use slint::winit_030::WinitWindowAccessor;
use slint::{ComponentHandle, LogicalPosition, LogicalSize};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::agent::{Agent, RenderOp, Talk, UiEvent};
use crate::canvas::{Canvas, HostContext};
use crate::computer::{self, ScreenGeometry};
use crate::config::{Config, HotkeyConfig, Paths};
use crate::store::Store;
use crate::hotkey::{HotkeyAction, Hotkeys};
use crate::platform;
use crate::schedule::Schedule;
use crate::toolbox;
use crate::tray::TrayAction;
use crate::voice::{Recorder, Voice};
use crate::{AgentWindow, Mode, SettingsWindow};

const BAR_WIDTH: f32 = 720.0;
const BAR_HEIGHT: f32 = 76.0;
/// 执行态小泡芙的窗口边长，四周留出摇晃的空间
const ORB_SIZE: f32 = 72.0;
/// 淡出动画的时长（与 app.slint 的 presence 一致，多留一帧），播完才真正隐藏窗口
const FADE_OUT: Duration = Duration::from_millis(140);

mod hotkey_recorder;
mod reminders;
mod mcp_settings;
mod settings;
mod stage;
mod voice;

pub use reminders::reminders_changed;
pub use voice::release_voice;

pub enum Command {
    /// `input_kind`：text 或 voice
    Run { instruction: String, input_kind: &'static str, cancel: CancellationToken, talk: Talk },
    /// 执行到点的定时
    Wake { schedule: Box<Schedule>, cancel: CancellationToken, talk: Talk },
    /// 设置保存后应用新配置；结果（错误说明）通过 reply 回传
    Reload { cfg: Box<Config>, reply: oneshot::Sender<Result<(), String>> },
    /// 设置窗口修改了某个 MCP 服务
    McpChanged { name: String },
    /// 程序退出：断开所有 MCP 连接（结束本地 MCP 进程）
    Shutdown { reply: oneshot::Sender<()> },
}

thread_local! {
    static APP: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
    /// 下一个被创建的窗口是否不进截图。显示窗口前由调用方设置，窗口创建钩子读取。
    static NEXT_WINDOW_PROTECTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static NEXT_WINDOW_UNIFIED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// 在底层 winit 窗口就绪后执行 `f`。
///
/// 事件循环运行起来之后，窗口第一次 `show()` 时底层窗口要等下一轮事件循环才可用，
/// 这时直接用 `with_winit_window` 会拿不到窗口，聚焦、鼠标穿透等设置就会静默失效。
pub fn when_window_ready<C: ComponentHandle + 'static>(
    component: &C,
    f: impl FnOnce(&slint::winit_030::winit::window::Window) + 'static,
) {
    let weak = component.as_weak();
    let _ = slint::spawn_local(async move {
        let Some(c) = weak.upgrade() else { return };
        match c.window().winit_window().await {
            Ok(w) => f(&w),
            Err(e) => tracing::warn!("窗口未就绪: {e}"),
        }
    });
}

/// 在调用 `show()` 之前声明：如果这次会创建新窗口，它是否应排除在截图之外。
pub fn set_next_window_protected(protected: bool) {
    NEXT_WINDOW_PROTECTED.with(|c| c.set(protected));
}

/// 窗口创建钩子调用：读取并复位
pub fn take_next_window_protected() -> bool {
    NEXT_WINDOW_PROTECTED.with(|c| c.replace(false))
}

/// 下一个被创建的窗口让内容延伸到标题栏下面（只影响 macOS）。用法同上。
pub fn set_next_window_unified_titlebar() {
    NEXT_WINDOW_UNIFIED.with(|c| c.set(true));
}

/// 窗口创建钩子调用：读取并复位
#[cfg(target_os = "macos")]
pub fn take_next_window_unified_titlebar() -> bool {
    NEXT_WINDOW_UNIFIED.with(|c| c.replace(false))
}

/// 从任意线程把一段逻辑投递到主线程的 App 上执行
pub fn post(f: impl FnOnce(&App) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(app) = APP.with(|a| a.borrow().clone()) {
            f(&app);
        }
    });
}

/// Agent 工作线程：串行处理指令
pub async fn agent_worker(mut agent: Agent, mut rx: mpsc::UnboundedReceiver<Command>) {
    loop {
        // 有 MCP 连接时睡到最早的闲置到期时刻；没有连接就只等指令，完全不唤醒
        let expiry = agent.mcp_next_expiry();
        // 有定时时睡到叫醒时刻，最多一分钟醒一次重新对表：电脑休眠期间计时器会停，系统时间也可能被改
        let wake = agent.next_wake().map(|d| d.min(Duration::from_secs(60)));
        tokio::select! {
            cmd = rx.recv() => {
                let Some(cmd) = cmd else { break };
                match cmd {
                    Command::Run { instruction, input_kind, cancel, talk } => {
                        agent
                            .run(&instruction, input_kind, cancel, talk, |ev| post(move |app| app.on_agent_event(ev)))
                            .await;
                    }
                    Command::Wake { schedule, cancel, talk } => {
                        agent
                            .run_scheduled(&schedule, cancel, talk, |ev| post(move |app| app.on_agent_event(ev)))
                            .await;
                    }
                    Command::Reload { cfg, reply } => {
                        let _ = reply.send(agent.reload(*cfg).map_err(|e| format!("{e:#}")));
                    }
                    Command::McpChanged { name } => agent.mcp_changed(&name).await,
                    Command::Shutdown { reply } => {
                        agent.shutdown().await;
                        let _ = reply.send(());
                        break;
                    }
                }
            }
            () = tokio::time::sleep_until(expiry.unwrap_or_else(std::time::Instant::now).into()), if expiry.is_some() => agent.mcp_tick().await,
            () = tokio::time::sleep(wake.unwrap_or_default()), if wake.is_some() => {
                for schedule in agent.take_due() {
                    post(move |app| app.wake(schedule));
                }
            }
        }
    }
}

pub struct App {
    window: AgentWindow,
    canvas: Canvas,
    /// 正在展示的图片和视频
    stage: RefCell<Vec<stage::Item>>,
    cmd_tx: mpsc::UnboundedSender<Command>,
    paths: Paths,
    state: RefCell<State>,
    hide_timer: slint::Timer,
    /// 淡出播完后隐藏窗口
    fade_timer: slint::Timer,
    /// 睡到最近一个工具提醒
    reminder_timer: slint::Timer,
    voice: Voice,
    /// 按下唤起键后计时，到点仍未松开就开始录音
    hold_timer: slint::Timer,
    /// 录音时刷新音量
    level_timer: slint::Timer,
    /// 设置窗口里刷新下载进度
    voice_status_timer: slint::Timer,
    runtime: tokio::runtime::Handle,
    /// 当前生效的配置
    cfg: RefCell<Config>,
    /// 模型配置无效的原因（来自 Agent），设置窗口里显示
    agent_config_error: RefCell<Option<String>>,
    hotkeys: Option<Hotkeys>,
    settings: RefCell<Option<SettingsWindow>>,
    /// 设置窗口里改过、还没保存的快捷键
    hotkey_draft: RefCell<HotkeyConfig>,
    /// 输入条是否开着：Agent 据此停手，等用户说完
    typing: watch::Sender<bool>,
    /// 主线程自己的数据库连接（设置窗口读写 MCP 配置用）
    store: Rc<Store>,
    /// MCP 页列表里各行对应的服务名
    mcp_names: RefCell<Vec<String>>,
}

#[derive(Default)]
struct State {
    shown: bool,
    busy: bool,
    cancel: Option<CancellationToken>,
    /// 任务进行中把插话送给 Agent
    talk: Option<mpsc::UnboundedSender<String>>,
    /// 没赶上上一个任务的话，等它结束后执行
    unheard: Option<String>,
    pending_confirm: Option<oneshot::Sender<bool>>,
    /// 正在执行定时任务：结果气泡一直留着，等用户点掉
    keep_result: bool,
    voice: voice::Phase,
    /// 每次语音输入加一，用来丢弃已取消的识别结果
    voice_seq: u64,
    recorder: Option<Recorder>,
}

pub struct InstallArgs {
    pub window: AgentWindow,
    pub cmd_tx: mpsc::UnboundedSender<Command>,
    pub paths: Paths,
    pub runtime: tokio::runtime::Handle,
    pub cfg: Config,
    pub agent_config_error: Option<String>,
    pub hotkeys: Option<Hotkeys>,
    pub voice: Voice,
    pub store: Store,
}

pub fn install(args: InstallArgs) {
    let store = Rc::new(args.store);
    let app = Rc::new(App {
        window: args.window,
        canvas: Canvas::new(HostContext::new(args.runtime.clone(), store.clone())),
        stage: RefCell::default(),
        cmd_tx: args.cmd_tx,
        paths: args.paths,
        state: RefCell::default(),
        hide_timer: slint::Timer::default(),
        fade_timer: slint::Timer::default(),
        reminder_timer: slint::Timer::default(),
        voice: args.voice,
        hold_timer: slint::Timer::default(),
        level_timer: slint::Timer::default(),
        voice_status_timer: slint::Timer::default(),
        runtime: args.runtime,
        cfg: RefCell::new(args.cfg),
        agent_config_error: RefCell::new(args.agent_config_error),
        hotkeys: args.hotkeys,
        settings: RefCell::default(),
        hotkey_draft: RefCell::default(),
        typing: watch::Sender::new(false),
        store,
        mcp_names: RefCell::default(),
    });

    // 淡出期间窗口还在，不再接受按键，免得连按回车重复提交
    app.window.on_submit(|text| {
        post(move |app| {
            if app.input_open() {
                app.submit(text.to_string(), "text");
            }
        })
    });
    app.window.on_dismiss(|| {
        post(|app| {
            if app.state.borrow().shown {
                app.dismiss();
            }
        })
    });
    app.window.on_open_settings(|| post(|app| app.settings_from_input()));
    app.window.on_confirm_reply(|ok| post(move |app| app.confirm_reply(ok)));

    APP.with(|a| *a.borrow_mut() = Some(app));
}

impl App {
    pub fn on_hotkey(&self, action: HotkeyAction) {
        match action {
            HotkeyAction::TogglePressed => self.toggle_pressed(),
            HotkeyAction::ToggleReleased => self.toggle_released(),
            HotkeyAction::Stop => self.stop(),
        }
    }

    pub fn on_tray(&self, action: TrayAction) {
        match action {
            TrayAction::OpenSettings => self.open_settings(),
            TrayAction::OpenDataDir => open_path(&self.paths.data_dir),
            TrayAction::Quit => {
                self.stop();
                let _ = slint::quit_event_loop();
            }
        }
    }

    /// 调试用：打开输入条、填入指令，稍后自动提交（环境变量 `DESK_AGENT_DEBUG_RUN`）。
    /// 多条指令用 `||` 隔开，前一条做完再执行下一条；`指令 >> 插话` 在执行中途插一句。
    pub fn debug_run(&self, instructions: String) {
        let (first, rest) = instructions.split_once("||").unwrap_or((&instructions, ""));
        let (first, rest) = (first.trim().to_string(), rest.to_string());
        self.open_input();
        self.window.set_query(first.clone().into());
        slint::Timer::single_shot(Duration::from_millis(1500), move || {
            post(move |app| {
                // `指令 >> 插话`：开始执行 4 秒后插一句
                let (task, aside) = first.split_once(">>").unwrap_or((&first, ""));
                app.submit(task.to_string(), "text");
                let aside = aside.trim().to_string();
                if !aside.is_empty() {
                    slint::Timer::single_shot(Duration::from_secs(4), || post(|app| app.open_input()));
                    slint::Timer::single_shot(Duration::from_secs(6), move || post(move |app| app.submit(aside, "text")));
                }
                if !rest.trim().is_empty() {
                    app.debug_run_next(rest);
                }
            })
        });
    }

    fn debug_run_next(&self, rest: String) {
        slint::Timer::single_shot(Duration::from_secs(4), move || {
            post(move |app| if app.state.borrow().busy { app.debug_run_next(rest) } else { app.debug_run(rest) })
        });
    }

    fn input_open(&self) -> bool {
        self.state.borrow().shown && self.window.get_mode() == Mode::Input
    }

    fn open_input(&self) {
        self.hide_timer.stop();
        // 结果气泡还显示着时也要记住：气泡不抢焦点，前台仍是用户的应用
        if !self.input_open() {
            platform::remember_frontmost_app();
        }
        self.window.set_query("".into());
        self.show(Mode::Input, BAR_HEIGHT, true);
        self.window.invoke_focus_input();
    }

    /// 收起输入条。任务还在执行时（正在等用户选择）换回小泡芙。
    fn close_input(&self) {
        self.hide();
        platform::restore_frontmost_app();
        if self.state.borrow().busy {
            self.show(Mode::Running, ORB_SIZE, false);
        }
    }

    /// 点了输入条右侧的齿轮：收起输入条，打开设置
    fn settings_from_input(&self) {
        self.cancel_voice();
        // 不切回原来的应用，设置窗口马上要拿到焦点
        self.hide();
        if self.state.borrow().busy {
            self.show(Mode::Running, ORB_SIZE, false);
        }
        self.open_settings();
    }

    fn submit(&self, instruction: String, input_kind: &'static str) {
        let instruction = instruction.trim().to_string();
        if instruction.is_empty() {
            return;
        }
        if self.state.borrow().busy {
            self.cancel_voice();
            if self.canvas.is_asking() {
                // Agent 正在等用户选择：这句话就是回答
                self.close_input();
                self.canvas.answer_in_words(&instruction);
            } else {
                // 插话：先送出去再收起输入条，Agent 一恢复就能看到
                let sent = self.state.borrow().talk.as_ref().is_some_and(|t| t.send(instruction.clone()).is_ok());
                if !sent {
                    self.state.borrow_mut().unheard = Some(instruction);
                }
                self.close_input();
            }
            return;
        }
        self.cancel_voice();
        self.hide();
        platform::restore_frontmost_app();

        // 整句就是「打开某个工具」：直接打开，不用等模型
        let tools = self.store.saved_tools().unwrap_or_default();
        if let Some(tool) = toolbox::match_direct(&instruction, &tools) {
            match self.canvas.render(&tool.request, None, true) {
                Ok(()) => return tracing::info!("直接打开工具「{}」", tool.name),
                Err(e) => tracing::warn!("直接打开工具失败，交给模型处理: {e}"),
            }
        }

        let (cancel, talk) = self.start_task(false);
        let _ = self.cmd_tx.send(Command::Run { instruction, input_kind, cancel, talk });
    }

    /// 进入执行态，返回取消用的 token 和插话通道
    fn start_task(&self, keep_result: bool) -> (CancellationToken, Talk) {
        let cancel = CancellationToken::new();
        let (tx, rx) = mpsc::unbounded_channel();
        {
            let mut s = self.state.borrow_mut();
            s.busy = true;
            s.keep_result = keep_result;
            s.cancel = Some(cancel.clone());
            s.talk = Some(tx);
        }
        self.show(Mode::Running, ORB_SIZE, false);
        (cancel, Talk::new(rx, self.typing.subscribe()))
    }

    /// 定时到点。用户正在输入或有任务在执行时稍后再试，但不能因为输入条一直开着就漏掉提醒。
    fn wake(&self, schedule: Schedule) {
        let typing = self.input_open() || self.state.borrow().voice != voice::Phase::Idle;
        let overdue = chrono::Local::now() - schedule.due > chrono::Duration::seconds(15);
        if self.state.borrow().busy || (typing && !overdue) {
            slint::Timer::single_shot(Duration::from_secs(2), move || post(move |app| app.wake(schedule)));
            return;
        }
        if typing {
            self.dismiss();
        }
        tracing::info!("定时唤醒 {}", schedule.describe());
        let (cancel, talk) = self.start_task(true);
        let _ = self.cmd_tx.send(Command::Wake { schedule: Box::new(schedule), cancel, talk });
    }

    fn on_agent_event(&self, event: UiEvent) {
        match event {
            UiEvent::Confirm { message, reply } => {
                self.state.borrow_mut().pending_confirm = Some(reply);
                platform::remember_frontmost_app();
                self.window.set_message(message.clone().into());
                self.show(Mode::Confirm, bubble_height(&message), true);
                self.window.invoke_focus_confirm();
            }
            UiEvent::Render { request, op, reply } => {
                let result = match op {
                    RenderOp::Check => self.canvas.check(&request),
                    RenderOp::Show => self.canvas.render(&request, None, false),
                    RenderOp::Ask(answer) => {
                        platform::remember_frontmost_app();
                        let (tx, rx) = oneshot::channel();
                        // 选完先把焦点还给用户原来的应用，再让 Agent 继续，免得它接着操作错窗口
                        let _ = slint::spawn_local(async move {
                            let result = rx.await;
                            platform::restore_frontmost_app();
                            if let Ok(a) = result {
                                let _ = answer.send(a);
                            }
                        });
                        self.canvas.render(&request, Some(tx), true)
                    }
                };
                if let Err(e) = &result {
                    tracing::warn!("界面 {} 编译失败:\n{e}", request.id);
                }
                let _ = reply.send(result);
            }
            UiEvent::Settings { request, reply } => {
                let _ = reply.send(self.settings_request(request));
            }
            UiEvent::Show { id, title, media, muted, reply } => self.stage_open(id, title, media, muted, reply),
            UiEvent::Window { request, reply } => {
                let _ = reply.send(self.window_request(&request));
            }
            UiEvent::Operate { request, reply } => {
                // 动作之间要让界面刷新，所以是异步的；App 一直活到程序退出
                let Some(app) = APP.with(|a| a.borrow().clone()) else { return };
                let _ = slint::spawn_local(async move {
                    let _ = reply.send(app.canvas.operate(&request).await);
                });
            }
            UiEvent::Stage { reply } => {
                let _ = reply.send(self.stage_status());
            }
            UiEvent::Playbook { request, reply } => {
                let _ = reply.send(self.playbook_request(&request));
            }
            UiEvent::Unheard { text } => self.state.borrow_mut().unheard = Some(text),
            // 用户正在插话时不打断，结束时还会显示结果
            UiEvent::Due { .. } if self.input_open() => {}
            UiEvent::Due { title } => {
                self.window.set_message(title.clone().into());
                self.window.set_result_ok(true);
                self.show(Mode::Result, bubble_height(&title), true);
            }
            UiEvent::Finished { text, ok } => {
                let keep = {
                    let mut s = self.state.borrow_mut();
                    s.busy = false;
                    s.cancel = None;
                    s.talk = None;
                    s.pending_confirm = None;
                    std::mem::take(&mut s.keep_result)
                };
                self.window.set_message(text.clone().into());
                self.window.set_result_ok(ok);
                self.hide_timer.stop();
                self.show(Mode::Result, bubble_height(&text), keep);
                let unheard = self.state.borrow_mut().unheard.take();
                if let Some(text) = unheard {
                    return self.submit(text, "text");
                }
                if keep {
                    return; // 用户可能不在电脑前：留到他点掉或再次唤起
                }

                let secs = (4.0 + text.chars().count() as f64 * 0.08).min(12.0);
                self.hide_timer.start(slint::TimerMode::SingleShot, Duration::from_secs_f64(secs), || {
                    post(|app| {
                        if app.window.get_mode() == Mode::Result {
                            app.hide();
                        }
                    })
                });
            }
        }
    }

    /// 显示一条提示气泡（不影响任务状态）
    pub fn notify(&self, text: &str, ok: bool) {
        if self.state.borrow().busy {
            return;
        }
        self.window.set_message(text.into());
        self.window.set_result_ok(ok);
        self.show(Mode::Result, bubble_height(text), false);
        self.hide_timer.start(slint::TimerMode::SingleShot, Duration::from_secs(10), || {
            post(|app| {
                if app.window.get_mode() == Mode::Result {
                    app.hide();
                }
            })
        });
    }

    fn confirm_reply(&self, approved: bool) {
        tracing::info!("确认结果: {approved}");
        let Some(reply) = self.state.borrow_mut().pending_confirm.take() else {
            return;
        };
        let _ = reply.send(approved);
        self.hide();
        platform::restore_frontmost_app();
        self.show(Mode::Running, ORB_SIZE, false);
    }

    fn dismiss(&self) {
        match self.window.get_mode() {
            Mode::Input => {
                self.cancel_voice();
                self.close_input();
            }
            // 任务进行中弹出的提醒：点掉后换回小泡芙
            Mode::Result if self.state.borrow().busy => self.show(Mode::Running, ORB_SIZE, false),
            Mode::Result => self.hide(),
            Mode::Confirm => self.confirm_reply(false),
            Mode::Running => {}
        }
    }

    /// 紧急停止：中断任务，并关闭所有全屏特效
    fn stop(&self) {
        self.canvas.close_overlays();
        if self.cancel_voice() {
            self.hide();
            platform::restore_frontmost_app();
        }
        let mut s = self.state.borrow_mut();
        s.keep_result = false;
        s.unheard = None;
        if let Some(cancel) = s.cancel.take() {
            tracing::info!("用户紧急停止");
            cancel.cancel();
        }
        if let Some(reply) = s.pending_confirm.take() {
            let _ = reply.send(false);
        }
    }

    /// 切换到指定状态并显示窗口。`interactive` 为 false 时窗口鼠标穿透且不抢焦点。
    fn show(&self, mode: Mode, height: f32, interactive: bool) {
        tracing::debug!("显示 {mode:?}");
        self.typing.send_replace(mode == Mode::Input);
        self.window.set_busy(self.state.borrow().busy);
        self.fade_timer.stop();
        place_and_show(&self.window, mode, height);
        when_window_ready(&self.window, move |w| {
            w.set_cursor_hittest(interactive).ok();
            if interactive && mode != Mode::Result {
                w.focus_window();
            }
        });
        self.state.borrow_mut().shown = true;
    }

    fn hide(&self) {
        self.typing.send_replace(false);
        self.hide_timer.stop();
        if !std::mem::replace(&mut self.state.borrow_mut().shown, false) {
            return;
        }
        // 先淡出再隐藏；期间鼠标直接穿透，不挡后面的操作
        self.window.set_open(false);
        when_window_ready(&self.window, |w| {
            w.set_cursor_hittest(false).ok();
        });
        self.fade_timer.start(slint::TimerMode::SingleShot, FADE_OUT, || {
            post(|app| {
                if !app.state.borrow().shown {
                    app.window.set_open(false); // 刚要淡入就被收起时，淡入可能晚一步才执行
                    let _ = app.window.hide();
                }
            })
        });
    }
}

/// 按状态摆放窗口（执行态的小泡芙在右上角，其余在屏幕中上方）并显示
fn place_and_show(window: &AgentWindow, mode: Mode, height: f32) {
    // 换状态时窗口会跳到新的位置和大小：先立即变透明，下一帧再淡入
    if !window.get_open() || window.get_mode() != mode {
        window.set_snap(true);
        window.set_open(false);
        window.get_presence(); // 属性是惰性求值的，读一次才会真正变成 0
        window.set_snap(false);
    }
    window.set_mode(mode);
    let screen = computer::primary_screen().unwrap_or(ScreenGeometry {
        x: 0.0,
        y: 0.0,
        width: 1440.0,
        height: 900.0,
    });
    let (w, h, x, y) = if mode == Mode::Running {
        let x = screen.x as f32 + screen.width as f32 - ORB_SIZE - 24.0;
        (ORB_SIZE, ORB_SIZE, x, screen.y as f32 + 40.0)
    } else {
        let x = screen.x as f32 + (screen.width as f32 - BAR_WIDTH) / 2.0;
        (BAR_WIDTH, height, x, screen.y as f32 + screen.height as f32 * 0.22)
    };
    let win = window.window();
    win.set_size(LogicalSize::new(w, h));
    win.set_position(LogicalPosition::new(x, y));
    set_next_window_protected(true);
    let shown = window.show();
    set_next_window_protected(false);
    if let Err(e) = shown {
        tracing::error!("显示窗口失败: {e}");
    }
    when_window_ready(window, {
        let window = window.as_weak();
        move |_| {
            if let Some(w) = window.upgrade() {
                w.set_open(true);
            }
        }
    });
}

/// 只显示一条提示气泡，几秒后结束程序（重复启动时用，不需要创建 App）
pub fn show_notice_and_exit(text: &str) -> anyhow::Result<()> {
    set_next_window_protected(true);
    let window = AgentWindow::new();
    set_next_window_protected(false);
    let window = window?;
    window.set_message(text.into());
    window.set_result_ok(true);
    window.on_dismiss(|| {
        let _ = slint::quit_event_loop();
    });
    place_and_show(&window, Mode::Result, bubble_height(text));
    slint::Timer::single_shot(Duration::from_secs(4), || {
        let _ = slint::quit_event_loop();
    });
    slint::run_event_loop_until_quit()?;
    Ok(())
}

/// 根据文字长度估算气泡高度
fn bubble_height(text: &str) -> f32 {
    let width: f32 = text.chars().map(|c| if c.is_ascii() { 9.5 } else { 17.5 }).sum();
    let usable = BAR_WIDTH - 16.0 - 40.0 - 32.0 - 160.0;
    let lines = (width / usable).ceil().max(1.0);
    (BAR_HEIGHT - 26.0 + lines * 26.0).clamp(BAR_HEIGHT, 260.0)
}

/// 用默认浏览器打开网址（调用方保证是 http/https）
pub fn open_url(url: &str) {
    open_path(std::path::Path::new(url));
}

fn open_path(path: &std::path::Path) {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(target_os = "windows") {
        "explorer"
    } else {
        "xdg-open"
    };
    if let Err(e) = std::process::Command::new(program).arg(path).spawn() {
        tracing::error!("打开 {} 失败: {e}", path.display());
    }
}
