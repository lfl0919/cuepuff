//! Agent 生成的 Slint 界面（需求 §4）：运行时编译、包进程序控制的窗口里显示。
//!
//! 模型只写 `export component Main { ... }`；程序在前面注入 `Host` 全局，
//! 在后面追加一个包装窗口 `DeskAgentRoot`，由程序决定窗口形态（overlay / panel）。

mod files;
mod host;
mod operate;
mod script;

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::winit_030::winit::event::{ElementState, WindowEvent};
use slint::winit_030::winit::keyboard::{KeyCode, PhysicalKey};
use slint::winit_030::{EventResult, WinitWindowAccessor};
use slint::{CloseRequestResponse, LogicalPosition, LogicalSize};
use slint_interpreter::{ComponentDefinition, ComponentHandle, ComponentInstance, Compiler, DiagnosticLevel};

use tokio::sync::oneshot;

use crate::computer;
use host::ToolState;
use crate::llm::{RenderRequest, UiMode};

pub use host::HostContext;
pub use operate::{Operated, PanelRequest};

/// 注入到模型代码之前的宿主接口
const PRELUDE: &str = r#"export global Host {
    in-out property <int> revision;
    // 界面的 init 在程序接好 Host 之前就会执行；这期间的请求先排队，接好后由程序补发
    in-out property <string> queued;
    callback fetch(id: string, method: string, url: string, headers: string, body: string);
    fetch(id, method, url, headers, body) => {
        self.queued += id + "\u{1f}" + method + "\u{1f}" + url + "\u{1f}" + headers + "\u{1f}" + body + "\u{1e}";
    }
    pure callback status(id: string) -> int;
    pure callback text(id: string) -> string;
    pure callback json(id: string, pointer: string) -> string;
    callback close();
    // 用户做出选择（仅 ask 模式有效）
    callback answer(value: string);
    pure callback emoji(text: string) -> image;
    // 长期保存一项内容；recall 在 init 里也能用，内容由程序在编译时写进来
    callback store(key: string, value: string);
    pure callback recall(key: string) -> string;
    recall(key) => { /*SAVED*/ "" }
    // 长期保存的列表。Slint 代码里不能增删数组元素，由程序代劳；内容一变，引用它的 for 自动刷新
    pure callback list(key: string) -> [string];
    list(key) => { self.images-ready ? self.empty-list : self.empty-list }
    in property <[string]> empty-list;
    callback list-add(key: string, value: string);
    callback list-set(key: string, index: int, value: string);
    callback list-remove(key: string, index: int);
    pure callback image(source: string) -> image;
    // 程序接好上面两个回调之后才为 true，触发绑定重新求值
    in-out property <bool> images-ready;
    // 有图片加载完时加一
    in-out property <int> images-loaded;
    // ---- JavaScript ----
    // 和 fetch 一样，init 里的调用先排队
    in-out property <string> queued-runs;
    callback run(function: string, argument: string);
    run(function, argument) => { self.queued-runs += function + "\u{1f}" + argument + "\u{1e}"; }
    pure callback result(function: string) -> string;
    in-out property <bool> running;
    in-out property <string> script-error;
    // 保存的内容、脚本结果、提醒变化时加一；引用了它们的绑定由程序负责刷新
    in-out property <int> data-revision;
    // ---- 用户的文件、剪贴板、浏览器：都要用户刚操作过才有效 ----
    callback pick-file(id: string, kinds: string);
    pure callback picked-name(id: string) -> string;
    pure callback picked-path(id: string) -> string;
    callback save-file(id: string, name: string, content: string);
    callback copy(text: string);
    callback open-url(url: string);
    // ---- 提醒：窗口关掉也会到点弹出 ----
    callback remind(key: string, seconds: int, text: string);
    callback cancel-reminder(key: string);
    pure callback seconds-left(key: string) -> int;
}
// 任意大小的 emoji（Text 里超过约 46px 的 emoji 画不出来）
export component Emoji inherits Image {
    in property <string> text;
    in property <length> size: 64px;
    width: size;
    height: size;
    image-fit: contain;
    source: Host.images-ready ? Host.emoji(self.text) : self.source-none;
    property <image> source-none;
}
// 本机或网上的图片，加载好后自动显示
export component Picture inherits Image {
    in property <string> src;
    image-fit: cover;
    source: Host.images-ready && Host.images-loaded >= 0 ? Host.image(self.src) : self.source-none;
    property <image> source-none;
}
"#;

const OVERLAY_DEFAULT_SECS: f64 = 8.0;
const OVERLAY_MAX_SECS: f64 = 60.0;
/// 用户一直不选时，等这么久就放弃
const ASK_TIMEOUT: Duration = Duration::from_secs(600);
/// 选定后界面再停留一会儿，让选中的动画放完
const ANSWER_LINGER: Duration = Duration::from_millis(500);

/// 用户对 ask 界面的回应。界面被关掉而没有选择时，发送端直接丢弃。
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    /// 在界面里选的
    Chosen(String),
    /// 没点界面，而是用输入条打字或说话回答
    Said(String),
    TimedOut,
}

struct Shown {
    instance: ComponentInstance,
    mode: UiMode,
    title: String,
    _timer: Option<slint::Timer>,
    /// 保存的内容，和界面里用的是同一份
    state: ToolState,
    /// 源码，改进工具时给模型看
    source: String,
    /// 正在等用户选择
    answer: Option<oneshot::Sender<Answer>>,
    /// 区分先后使用同一个 id 的界面
    serial: u64,
}

/// 管理所有 Agent 画出来的界面。只在主线程使用。
pub struct Canvas {
    host: HostContext,
    shown: Rc<std::cell::RefCell<HashMap<String, Shown>>>,
    serial: Cell<u64>,
}

impl Canvas {
    pub fn new(host: HostContext) -> Self {
        Self { host, shown: Rc::default(), serial: Cell::new(0) }
    }

    /// 只检查能不能编译，不显示
    pub fn check(&self, req: &RenderRequest) -> Result<(), String> {
        check_script(req)?;
        compile(req, &[]).map(|_| ())
    }

    /// 编译并显示。失败时返回给模型看的错误说明（行号对应模型自己的代码）。
    /// `answer` 不为空时等用户选择，结果通过它传回。
    ///
    /// `focus` 为 false 时只显示到最前，不抢走用户正在用的应用的键盘焦点。
    pub fn render(&self, req: &RenderRequest, answer: Option<oneshot::Sender<Answer>>, focus: bool) -> Result<(), String> {
        let asking = answer.is_some();
        let serial = self.serial.get() + 1;
        self.serial.set(serial);
        check_script(req)?;
        let definition = compile(req, &self.host.saved(&req.id))?;
        let instance = definition.create().map_err(|e| format!("创建界面失败：{e}"))?;
        let gesture = Gesture::default();
        let state = self.host.install(&instance, req, gesture.clone()).map_err(|e| format!("注入 Host 失败：{e}"))?;

        // 同一个 id 替换旧界面
        self.close(&req.id);

        let window = instance.window();
        let screen = computer::primary_screen().map_err(|e| format!("{e:#}"))?;
        if req.mode == UiMode::Overlay {
            window.set_position(LogicalPosition::new(screen.x as f32, screen.y as f32));
            window.set_size(LogicalSize::new(screen.width as f32, screen.height as f32));
        }
        self.watch_input(&instance, &req.id, gesture.clone(), asking);
        if asking {
            self.accept_answers(&instance, &req.id, serial, gesture);
        }
        let timer = match req.mode {
            _ if asking => {
                let shown = Rc::downgrade(&self.shown);
                let id = req.id.clone();
                let timer = slint::Timer::default();
                timer.start(slint::TimerMode::SingleShot, ASK_TIMEOUT, move || {
                    if let Some(shown) = shown.upgrade() {
                        reply(&shown, &id, Answer::TimedOut);
                        close_in(&shown, &id);
                    }
                });
                Some(timer)
            }
            UiMode::Overlay => {
                let secs = req.duration.unwrap_or(OVERLAY_DEFAULT_SECS).clamp(1.0, OVERLAY_MAX_SECS);
                let shown = Rc::downgrade(&self.shown);
                let id = req.id.clone();
                let timer = slint::Timer::default();
                timer.start(slint::TimerMode::SingleShot, Duration::from_secs_f64(secs), move || {
                    if let Some(shown) = shown.upgrade() {
                        close_in(&shown, &id);
                    }
                });
                Some(timer)
            }
            UiMode::Panel => None,
        };
        if req.mode == UiMode::Panel {
            let shown = Rc::downgrade(&self.shown);
            let id = req.id.clone();
            window.on_close_requested(move || {
                if let Some(shown) = shown.upgrade() {
                    // 延后移除，避免在回调里释放窗口自身
                    let id = id.clone();
                    slint::Timer::single_shot(Duration::ZERO, move || close_in(&shown, &id));
                }
                CloseRequestResponse::HideWindow
            });
        }

        crate::ui::set_next_window_protected(false);
        instance.show().map_err(|e| format!("显示界面失败：{e}"))?;
        if req.mode == UiMode::Panel {
            // 窗口尺寸要等布局完成后才由内容决定，下一轮事件循环再居中
            let weak = instance.as_weak();
            slint::Timer::single_shot(Duration::from_millis(30), move || {
                if let Some(inst) = weak.upgrade() {
                    let w = inst.window();
                    let size = w.size().to_logical(w.scale_factor());
                    let x = screen.x as f32 + (screen.width as f32 - size.width) / 2.0;
                    let y = screen.y as f32 + (screen.height as f32 - size.height) / 3.0;
                    w.set_position(LogicalPosition::new(x.max(0.0), y.max(0.0)));
                }
            });
        }
        let mode = req.mode;
        // Agent 画的界面会出现在截图里（创建时未设保护，见 main.rs），之后 Agent 能看到并操作它
        crate::ui::when_window_ready(&instance, move |w| match mode {
            UiMode::Overlay if !asking => {
                w.set_cursor_hittest(false).ok();
            }
            _ if focus || asking => w.focus_window(),
            _ => crate::platform::order_front(w),
        });

        tracing::info!("显示界面 {} ({:?})", req.id, req.mode);

        // Host.close() 关闭自己
        let shown_weak = Rc::downgrade(&self.shown);
        let id = req.id.clone();
        let _ = instance.set_global_callback("Host", "close", move |_| {
            if let Some(shown) = shown_weak.upgrade() {
                let id = id.clone();
                slint::Timer::single_shot(Duration::ZERO, move || close_in(&shown, &id));
            }
            slint_interpreter::Value::Void
        });

        self.shown
            .borrow_mut()
            .insert(req.id.clone(), Shown { instance, mode: req.mode, title: req.title.clone().unwrap_or_else(|| req.id.clone()), _timer: timer, state, source: describe_source(req), answer, serial });
        Ok(())
    }

    /// 记下用户在这个窗口里真实的点击和按键；等用户选择时 Esc 表示放弃。
    fn watch_input(&self, instance: &ComponentInstance, id: &str, gesture: Gesture, asking: bool) {
        let (shown, ui) = (Rc::downgrade(&self.shown), id.to_string());
        instance.window().on_winit_window_event(move |_, event| {
            match event {
                WindowEvent::MouseInput { state: ElementState::Pressed, .. } => gesture.touch(),
                WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                    if asking && event.physical_key == PhysicalKey::Code(KeyCode::Escape) {
                        if let Some(shown) = shown.upgrade() {
                            let ui = ui.clone();
                            slint::Timer::single_shot(Duration::ZERO, move || close_in(&shown, &ui));
                        }
                        return EventResult::PreventDefault;
                    }
                    gesture.touch();
                }
                _ => {}
            }
            EventResult::Propagate
        });
    }

    /// 接上 `Host.answer`
    fn accept_answers(&self, instance: &ComponentInstance, id: &str, serial: u64, gesture: Gesture) {
        let (shown, id) = (Rc::downgrade(&self.shown), id.to_string());
        let _ = instance.set_global_callback("Host", "answer", move |args| {
            let value = match args.first() {
                Some(slint_interpreter::Value::String(s)) => s.to_string(),
                Some(slint_interpreter::Value::Number(n)) => n.to_string(),
                _ => String::new(),
            };
            // 界面代码是模型写的，可能在 init 或定时器里自己调用 answer：没有真实的点击或按键就不算数
            if !gesture.ever() {
                tracing::warn!("界面 {id} 在用户操作之前就给出了选择「{value}」，已忽略");
                return slint_interpreter::Value::Void;
            }
            let Some(shown) = shown.upgrade() else { return slint_interpreter::Value::Void };
            if reply(&shown, &id, Answer::Chosen(value)) {
                let id = id.clone();
                slint::Timer::single_shot(ANSWER_LINGER, move || {
                    // 这段时间里可能已经换成了同 id 的新界面
                    if shown.borrow().get(&id).is_some_and(|s| s.serial == serial) {
                        close_in(&shown, &id);
                    }
                });
            }
            slint_interpreter::Value::Void
        });
    }

    /// 是否有界面在等用户选择
    pub fn is_asking(&self) -> bool {
        self.shown.borrow().values().any(|s| s.answer.is_some())
    }

    /// 用户用打字或说话代替了点击：作为回答传回，并关闭界面
    pub fn answer_in_words(&self, text: &str) {
        let asking = |s: &Shown| s.answer.is_some();
        let id = self.shown.borrow().iter().find(|(_, s)| asking(s)).map(|(id, _)| id.clone());
        if let Some(id) = id {
            reply(&self.shown, &id, Answer::Said(text.to_string()));
            self.close(&id);
        }
    }

    /// 正在显示的小窗口：(id, 标题)。全屏特效不能移动，不包括在内。
    pub fn panels(&self) -> Vec<(String, String)> {
        let shown = self.shown.borrow();
        let mut list: Vec<_> = shown.iter().filter(|(_, s)| s.mode == UiMode::Panel).collect();
        list.sort_by_key(|(_, s)| s.serial);
        list.into_iter().map(|(id, s)| (id.clone(), s.title.clone())).collect()
    }

    /// 对某个界面的窗口做操作；界面已关闭时返回 None
    pub fn with_window<R>(&self, id: &str, f: impl FnOnce(&slint::Window) -> R) -> Option<R> {
        self.shown.borrow().get(id).map(|s| f(s.instance.window()))
    }

    fn instance(&self, id: &str) -> Option<ComponentInstance> {
        self.shown.borrow().get(id).map(|s| s.instance.clone_strong())
    }

    /// 打开着就用窗口里那份，否则从数据库读
    fn state(&self, id: &str) -> ToolState {
        self.shown.borrow().get(id).map(|s| s.state.clone()).unwrap_or_else(|| self.host.state(id))
    }

    fn source(&self, id: &str) -> Option<String> {
        self.shown.borrow().get(id).map(|s| s.source.clone())
    }

    fn data_changed(&self, id: &str) {
        if let Some(inst) = self.instance(id) {
            host::bump(&inst, "data-revision");
        }
    }

    /// 脚本是否还在运行
    fn is_running(&self, id: &str) -> bool {
        self.instance(id).is_some_and(|i| i.get_global_property("Host", "running") == Ok(slint_interpreter::Value::Bool(true)))
    }

    pub fn close(&self, id: &str) {
        close_in(&self.shown, id);
    }

    /// 紧急停止时关闭所有全屏特效，以及等用户选择的界面
    pub fn close_overlays(&self) {
        let ids: Vec<String> = self
            .shown
            .borrow()
            .iter()
            .filter(|(_, s)| s.mode == UiMode::Overlay || s.answer.is_some())
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            self.close(&id);
        }
    }
}

/// 用户在某个窗口里的操作。界面代码是模型写的，涉及用户的事（选文件、剪贴板、替用户做选择）
/// 必须由用户亲手触发，不能由 init 或定时器自己发起。
#[derive(Clone, Default)]
pub struct Gesture(Rc<Cell<Option<Instant>>>);

impl Gesture {
    fn touch(&self) {
        self.0.set(Some(Instant::now()));
    }

    fn ever(&self) -> bool {
        self.0.get().is_some()
    }

    /// 刚刚操作过
    fn recent(&self) -> bool {
        self.0.get().is_some_and(|t| t.elapsed() < Duration::from_secs(2))
    }
}

fn describe_source(req: &RenderRequest) -> String {
    let script = req.script.as_deref().map(|s| format!("\n\nscript:\n{s}")).unwrap_or_default();
    format!("code:\n{}{script}", req.code)
}

fn check_script(req: &RenderRequest) -> Result<(), String> {
    match req.script.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(source) => script::check(source, &req.code).map_err(|e| format!("script 有错误：{e}")),
        None if req.code.contains("Host.run(") => Err("用了 Host.run，但没有提供 script".into()),
        None => Ok(()),
    }
}

/// 编译模型的代码。失败时返回给模型看的错误：行号对应模型自己的代码，并附上出错的那一行。
fn compile(req: &RenderRequest, saved: &[(String, String)]) -> Result<ComponentDefinition, String> {
    let code = normalize(&req.code);
    // 都写在同一行，不影响错误行号的换算
    let recall: String = saved.iter().map(|(k, v)| format!("key == {} ? {} : ", quote(k), quote(v))).collect();
    let prelude = PRELUDE.replace("/*SAVED*/", &recall);
    let source = format!("{prelude}{code}\n{}", wrapper(req));
    let prelude_lines = PRELUDE.lines().count();
    let code_lines: Vec<&str> = code.lines().collect();

    let result = pollster::block_on(
        Compiler::default().build_from_source(source, format!("render_ui/{}.slint", req.id).into()),
    );
    let mut errors = Vec::new();
    let mut last_line = 0;
    for d in result.diagnostics().filter(|d| d.level() == DiagnosticLevel::Error) {
        let (line, col) = d.line_column();
        match line.checked_sub(prelude_lines) {
            Some(l) if l >= 1 && l <= code_lines.len() => {
                errors.push(format!("第 {l} 行第 {col} 列：{}", d.message()));
                // 同一行的多条错误只附一次源码
                if l != last_line {
                    errors.push(format!("    {}", code_lines[l - 1].trim()));
                    last_line = l;
                }
            }
            _ => errors.push(format!("（包装代码）{}", d.message())),
        }
        if errors.len() >= 20 {
            break;
        }
    }
    if !errors.is_empty() {
        return Err(errors.join("\n"));
    }
    result.component("DeskAgentRoot").ok_or_else(|| "找不到 Main 组件，请用 `export component Main`".into())
}

/// 把回应交给 Agent；每个界面只有第一次有效
fn reply(shown: &std::cell::RefCell<HashMap<String, Shown>>, id: &str, answer: Answer) -> bool {
    let sender = shown.borrow_mut().get_mut(id).and_then(|s| s.answer.take());
    match sender {
        Some(tx) => {
            tracing::info!("界面 {id} 的回应: {answer:?}");
            tx.send(answer).is_ok()
        }
        None => false,
    }
}

/// 任意文字 → Slint 字符串字面量
fn quote(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if c.is_control() => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn close_in(shown: &std::cell::RefCell<HashMap<String, Shown>>, id: &str) {
    let removed = shown.borrow_mut().remove(id);
    if let Some(s) = removed {
        tracing::info!("关闭界面 {id}");
        let _ = s.instance.hide();
    }
}

/// 兼容模型写成 `inherits Window` 的情况：改为普通组件，窗口由包装层提供。
fn normalize(code: &str) -> String {
    code.replace("component Main inherits Window", "component Main")
}

fn wrapper(req: &RenderRequest) -> String {
    match req.mode {
        UiMode::Overlay => r#"
export component DeskAgentRoot inherits Window {
    no-frame: true;
    always-on-top: true;
    background: transparent;
    Main { width: parent.width; height: parent.height; }
}"#
        .to_string(),
        UiMode::Panel => {
            let title = req.title.as_deref().unwrap_or("CuePuff").replace(['"', '\\'], "");
            let ask = req.ask;
            format!(
                r#"
export component DeskAgentRoot inherits Window {{
    title: "{title}";
    always-on-top: {ask};
    min-width: 160px;
    min-height: 80px;
    VerticalLayout {{ Main {{ }} }}
}}"#
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(mode: UiMode, code: &str) -> RenderRequest {
        RenderRequest { id: "t".into(), mode, code: code.into(), script: None, duration: None, title: None, ask: false }
    }

    fn check(mode: UiMode, code: &str) {
        if let Err(e) = compile(&req(mode, code), &[]) {
            panic!("编译失败：\n{e}");
        }
    }

    /// 系统提示里的两个示例必须能编译
    #[test]
    fn prompt_examples_compile() {
        check(UiMode::Overlay, include_str!("../../examples/fireworks.slint"));
        check(UiMode::Panel, include_str!("../../examples/weather.slint"));
        check(UiMode::Panel, include_str!("../../examples/todo.slint"));
        check(UiMode::Panel, include_str!("../../examples/pomodoro.slint"));
        let mut r = req(UiMode::Panel, include_str!("../../examples/expenses.slint"));
        r.script = Some(include_str!("../../examples/expenses.js").into());
        check_script(&r).unwrap();
        compile(&r, &[]).map(|_| ()).unwrap();
        // 忘了给 script 时要说清楚
        r.script = None;
        assert!(check_script(&r).unwrap_err().contains("script"));
    }

    /// 系统提示「Slint 要点」里写到的语法必须真实可用
    #[test]
    fn documented_syntax_compiles() {
        check(
            UiMode::Panel,
            r#"export component Main {
    in-out property <string> display: "12.5";
    in-out property <float> acc: 3;
    function calc() {
        let cur = root.display.to-float();
        if (root.display.starts-with("-") || root.display.is-empty) {
            root.display = "0";
        } else {
            root.display = (root.acc + cur).to-fixed(2);
        }
        root.display = "结果：" + root.acc + " / " + Math.round(cur);
        root.display = root.display.replace-all("a", "b") + root.display.character-count;
    }
    in property <float> t: animation-tick() / 1ms / 1000;
    Text { text: root.display; y: 10px * Math.sin(root.t * 180deg) + 5px * Math.sin(root.t * 3rad + root.acc * 1rad); }
    Rectangle { border-top-left-radius: 8px; border-top-right-radius: 8px; }
    Rectangle { border-radius: 12px; clip: true; Picture { src: "~/a.png"; width: 100%; height: 100%; image-fit: contain; } }
    Emoji { text: "🍲"; size: 120px; x: 10px; opacity: 0.9; }
    GridLayout { spacing-horizontal: 8px; spacing-vertical: 4px; Row { Text { text: "🍲"; } } }
    TouchArea { clicked => { root.calc(); } }
}"#,
        );
    }

    /// 保存过的内容在 init 里就能读到，任何字符都不会破坏代码
    #[test]
    fn saved_data_is_available_in_init() {
        let nasty = "第一行\n\"引号\" \\反斜杠 \\{插值} 😀\u{7}";
        let r = req(
            UiMode::Panel,
            "export component Main {\n    out property <string> got;\n    init => { root.got = Host.recall(\"k\"); Host.store(\"k\", root.got); }\n}",
        );
        let saved = [("k".to_string(), nasty.to_string()), ("另一个 \"key\"".to_string(), "x".into())];
        let source_ok = compile(&r, &saved);
        assert!(source_ok.is_ok(), "{:?}", source_ok.err());
        // `\{` 在 Slint 里是插值，反斜杠必须转义；控制字符写成 \u{..}
        assert_eq!(quote("a\"b\\{c}\n\u{7}"), r#""a\"b\\{c}\n\u{7}""#);
    }

    /// 系统提示「让用户选」里写到的用法
    #[test]
    fn ask_syntax_compiles() {
        for mode in [UiMode::Overlay, UiMode::Panel] {
            let mut r = req(
                mode,
                r#"export component Main {
    in-out property <string> picked;
    for name in ["火锅", "面"]: Rectangle {
        background: touch.has-hover || root.picked == name ? #ffffff40 : #000000b0;
        touch := TouchArea { mouse-cursor: pointer; clicked => { root.picked = name; Host.answer("选了 " + name); } }
    }
}"#,
            );
            r.ask = true;
            compile(&r, &[]).map(|_| ()).unwrap();
        }
    }

    /// 错误信息要带模型代码里的行号和出错的源码
    #[test]
    fn errors_point_to_model_code() {
        let Err(err) = compile(&req(
            UiMode::Panel,
            "export component Main {\n    function f() {\n        property <float> cur: 1;\n    }\n}",
        ), &[]) else {
            panic!("应当编译失败");
        };
        assert!(err.contains("第 3 行"), "{err}");
        assert!(err.contains("property <float> cur: 1;"), "{err}");
    }
}
