//! Windows UI Automation（UIA）实现。
//!
//! 未经 Windows 实机验证（P3）。只依赖 `uiautomation`、`windows` 和 `types.rs`，
//! 可以单独做 Windows 目标的编译检查。
//!
//! TODO(P3)：UIA 返回的是物理像素坐标，需要在实机确认与 computer 模块的逻辑坐标换算。

use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use uiautomation::controls::ControlType;
use uiautomation::patterns::{
    UIExpandCollapsePattern, UIInvokePattern, UISelectionItemPattern, UITogglePattern, UIValuePattern,
};
use uiautomation::types::Handle as HwndHandle;
use uiautomation::{UIAutomation, UIElement, UITreeWalker};
use windows::Win32::Foundation::{CloseHandle, HWND};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, SetForegroundWindow, ShowWindow, SW_RESTORE};
use windows::core::PWSTR;

use super::MAX_ELEMENTS;
use super::types::*;

/// 快照里元素的原生句柄
pub struct Handle(UIElement);
// SAFETY: UIA 以多线程套间（MTA）初始化，元素接口可跨线程使用
unsafe impl Send for Handle {}

const MAX_NODES: usize = 3000;
const MAX_DEPTH: usize = 40;
const TIME_BUDGET: Duration = Duration::from_secs(2);

/// 一个顶层窗口
struct TopWindow {
    element: UIElement,
    title: String,
    process: String,
    hwnd: Option<HWND>,
}

fn automation() -> Result<UIAutomation> {
    UIAutomation::new().map_err(|e| anyhow!("初始化 UI Automation 失败：{e}"))
}

fn top_windows(auto: &UIAutomation) -> Result<Vec<TopWindow>> {
    let root = auto.get_root_element()?;
    let walker = auto.get_control_view_walker()?;
    let mut out = Vec::new();
    let mut next = walker.get_first_child(&root).ok();
    while let Some(w) = next {
        let title = w.get_name().unwrap_or_default();
        let class = w.get_classname().unwrap_or_default();
        if !title.is_empty() && class != "Shell_TrayWnd" && !w.is_offscreen().unwrap_or(false) {
            let process = w.get_process_id().ok().and_then(process_name).unwrap_or_default();
            let hwnd = w.get_native_window_handle().ok().map(HWND::from);
            out.push(TopWindow { element: w.clone(), title, process, hwnd });
        }
        next = walker.get_next_sibling(&w).ok();
    }
    Ok(out)
}

/// 进程可执行文件名（不含扩展名），如 chrome、idea64
fn process_name(pid: u32) -> Option<String> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(handle);
        if !ok {
            return None;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        std::path::Path::new(&path).file_stem().map(|s| s.to_string_lossy().to_string())
    }
}

/// 给用户看的应用名：窗口标题里最后一个「 - 」后面的部分，没有时用进程名
fn app_name(w: &TopWindow) -> String {
    w.title.rsplit(" - ").next().filter(|s| !s.is_empty()).unwrap_or(&w.process).trim().to_string()
}

fn matches(w: &TopWindow, wanted: &str) -> bool {
    let wanted = wanted.to_lowercase();
    [app_name(w), w.process.clone(), w.title.clone()]
        .iter()
        .any(|n| !n.is_empty() && n.to_lowercase().contains(&wanted))
}

fn foreground(auto: &UIAutomation) -> Option<UIElement> {
    let hwnd = unsafe { GetForegroundWindow() };
    auto.element_from_handle(HwndHandle::from(hwnd)).ok()
}

pub fn list_apps() -> Result<Vec<AppInfo>> {
    let auto = automation()?;
    let front_pid = foreground(&auto).and_then(|e| e.get_process_id().ok());
    let mut apps: Vec<AppInfo> = Vec::new();
    for w in top_windows(&auto)? {
        let name = app_name(&w);
        let frontmost = w.element.get_process_id().ok() == front_pid;
        match apps.iter_mut().find(|a| a.name == name) {
            Some(a) => a.windows.push(w.title.clone()),
            None => apps.push(AppInfo { name, frontmost, windows: vec![w.title.clone()] }),
        }
    }
    Ok(apps)
}

pub fn frontmost_app() -> Option<String> {
    let auto = automation().ok()?;
    let front = foreground(&auto)?;
    let pid = front.get_process_id().ok()?;
    top_windows(&auto).ok()?.into_iter().find(|w| w.element.get_process_id().ok() == Some(pid)).map(|w| app_name(&w))
}

pub fn activate(app: &str) -> Result<Option<String>> {
    let previous = frontmost_app();
    let auto = automation()?;
    let window = top_windows(&auto)?.into_iter().find(|w| matches(w, app)).ok_or_else(|| anyhow!("没有找到应用「{app}」的窗口"))?;
    if let Some(hwnd) = window.hwnd {
        unsafe {
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = SetForegroundWindow(hwnd);
        }
    } else {
        window.element.set_focus()?;
    }
    Ok(previous)
}

pub fn snapshot(app: Option<&str>, menu: Option<&str>) -> Result<(Snapshot, Vec<Handle>)> {
    let auto = automation()?;
    let walker = auto.get_control_view_walker()?;
    let windows = top_windows(&auto)?;
    let front_pid = foreground(&auto).and_then(|e| e.get_process_id().ok());
    let window = match app {
        Some(name) => windows.iter().find(|w| matches(w, name)),
        None => windows.iter().find(|w| w.element.get_process_id().ok() == front_pid),
    }
    .ok_or_else(|| anyhow!("没有找到应用「{}」的窗口", app.unwrap_or("前台")))?;
    let frontmost = window.element.get_process_id().ok() == front_pid;
    let name = app_name(window);

    let mut walker_state = Walker { started: Instant::now(), visited: 0, truncated: false, elements: Vec::new(), handles: Vec::new(), texts: 0 };
    match menu {
        Some(path) => walker_state.menu(&auto, &walker, &window.element, path)?,
        None => {
            walker_state.walk(&walker, &window.element, &Area::Window(window.title.clone()), 0);
            if frontmost {
                walker_state.taskbar(&auto, &walker);
            }
        }
    }
    let snapshot = Snapshot { app: name, frontmost, truncated: walker_state.truncated, elements: walker_state.elements };
    Ok((snapshot, walker_state.handles))
}

pub fn perform(handle: &Handle, element: &Element, action: &Action) -> Result<String> {
    let e = &handle.0;
    let what = match action {
        Action::Press => {
            if let Ok(p) = e.get_pattern::<UIInvokePattern>() {
                p.invoke()?;
            } else if let Ok(p) = e.get_pattern::<UITogglePattern>() {
                p.toggle()?;
            } else if let Ok(p) = e.get_pattern::<UISelectionItemPattern>() {
                p.select()?;
            } else if let Ok(p) = e.get_pattern::<UIExpandCollapsePattern>() {
                p.expand()?;
            } else {
                bail!("{}「{}」不支持按下，可以改用 click", element.kind, element.name);
            }
            "按下"
        }
        Action::SetValue(v) => {
            e.get_pattern::<UIValuePattern>()
                .map_err(|_| anyhow!("{}「{}」不能直接填值，可以先 focus 再用 type 输入", element.kind, element.name))?
                .set_value(v)?;
            "填入"
        }
        Action::Focus => {
            e.set_focus()?;
            "聚焦"
        }
        Action::ShowMenu => {
            e.get_pattern::<UIExpandCollapsePattern>().map_err(|_| anyhow!("这个元素没有可展开的菜单"))?.expand()?;
            "展开"
        }
        Action::Raise => {
            e.set_focus()?;
            "提到最前"
        }
    };
    Ok(format!("已{what}{}「{}」", element.kind, element.name))
}

fn kind_of(t: ControlType) -> Option<&'static str> {
    Some(match t {
        ControlType::Button => "按钮",
        ControlType::SplitButton => "按钮",
        ControlType::CheckBox => "复选框",
        ControlType::RadioButton => "单选框",
        ControlType::ComboBox => "下拉框",
        ControlType::Edit => "输入框",
        ControlType::Document => "文本区",
        ControlType::Hyperlink => "链接",
        ControlType::Slider => "滑块",
        ControlType::Spinner => "步进器",
        ControlType::MenuItem => "菜单项",
        ControlType::TabItem => "标签页",
        ControlType::ListItem | ControlType::TreeItem | ControlType::DataItem => "列表项",
        ControlType::Text => "文字",
        _ => return None,
    })
}

struct Walker {
    started: Instant,
    visited: usize,
    truncated: bool,
    elements: Vec<Element>,
    handles: Vec<Handle>,
    texts: usize,
}

impl Walker {
    fn full(&mut self) -> bool {
        if self.elements.len() >= MAX_ELEMENTS || self.visited >= MAX_NODES || self.started.elapsed() > TIME_BUDGET {
            self.truncated = true;
        }
        self.truncated
    }

    fn push(&mut self, e: &UIElement, kind: &str, area: Area) {
        let name = e.get_name().unwrap_or_default();
        let value = e.get_pattern::<UIValuePattern>().ok().and_then(|p| p.get_value().ok());
        let frame = e.get_bounding_rectangle().ok().and_then(|r| {
            (r.get_width() > 0 && r.get_height() > 0).then(|| Rect {
                x: r.get_left() as f64,
                y: r.get_top() as f64,
                w: r.get_width() as f64,
                h: r.get_height() as f64,
            })
        });
        let role = e.get_control_type().map(|t| format!("{t:?}")).unwrap_or_default();
        self.elements.push(Element {
            id: self.elements.len() as u32 + 1,
            role,
            kind: kind.to_string(),
            name: short(&name, 60),
            value: value.map(|v| short(&v, 80)),
            frame,
            enabled: e.is_enabled().unwrap_or(true),
            area,
        });
        self.handles.push(Handle(e.clone()));
    }

    fn walk(&mut self, walker: &UITreeWalker, e: &UIElement, area: &Area, depth: usize) {
        if depth > MAX_DEPTH || self.full() {
            return;
        }
        self.visited += 1;
        let control = e.get_control_type().ok();
        if let Some(kind) = control.and_then(kind_of) {
            let is_text = control == Some(ControlType::Text);
            let visible = !e.is_offscreen().unwrap_or(false);
            let has_name = !e.get_name().unwrap_or_default().trim().is_empty();
            if visible && (!is_text || (has_name && self.texts < 40)) {
                if is_text {
                    self.texts += 1;
                }
                self.push(e, kind, area.clone());
            }
            if !matches!(control, Some(ControlType::ListItem | ControlType::TreeItem | ControlType::DataItem)) {
                return;
            }
        }
        let mut next = walker.get_first_child(e).ok();
        while let Some(child) = next {
            self.walk(walker, &child, area, depth + 1);
            if self.full() {
                return;
            }
            next = walker.get_next_sibling(&child).ok();
        }
    }

    /// 任务栏上的应用按钮
    fn taskbar(&mut self, auto: &UIAutomation, walker: &UITreeWalker) {
        let Ok(root) = auto.get_root_element() else { return };
        let mut next = walker.get_first_child(&root).ok();
        while let Some(w) = next {
            if w.get_classname().unwrap_or_default() == "Shell_TrayWnd" {
                self.collect_buttons(walker, &w, 0);
                return;
            }
            next = walker.get_next_sibling(&w).ok();
        }
    }

    fn collect_buttons(&mut self, walker: &UITreeWalker, e: &UIElement, depth: usize) {
        if depth > 12 || self.full() {
            return;
        }
        if e.get_control_type().ok() == Some(ControlType::Button) && !e.get_name().unwrap_or_default().is_empty() {
            self.push(e, "任务栏图标", Area::Dock);
            return;
        }
        let mut next = walker.get_first_child(e).ok();
        while let Some(child) = next {
            self.collect_buttons(walker, &child, depth + 1);
            next = walker.get_next_sibling(&child).ok();
        }
    }

    /// 传统菜单栏：逐级展开菜单（Windows 的子菜单项在展开前不存在）
    fn menu(&mut self, auto: &UIAutomation, walker: &UITreeWalker, window: &UIElement, path: &str) -> Result<()> {
        let mut scope = find_descendant(walker, window, ControlType::MenuBar, 6)
            .ok_or_else(|| anyhow!("这个窗口没有传统菜单栏，可以直接读取窗口元素"))?;
        for part in path.split('/').map(str::trim).filter(|p| !p.is_empty()) {
            let item = find_named(walker, &scope, part, 4).ok_or_else(|| anyhow!("没有找到菜单「{part}」"))?;
            if let Ok(p) = item.get_pattern::<UIExpandCollapsePattern>() {
                p.expand()?;
                std::thread::sleep(Duration::from_millis(300));
            }
            // 展开后的菜单通常是一个新的顶层 Menu 元素
            let root = auto.get_root_element()?;
            scope = find_descendant(walker, &root, ControlType::Menu, 2).unwrap_or(item);
        }
        let mut next = walker.get_first_child(&scope).ok();
        while let Some(child) = next {
            if child.get_control_type().ok() == Some(ControlType::MenuItem) && !child.get_name().unwrap_or_default().is_empty() {
                self.push(&child, "菜单项", Area::Menu(path.to_string()));
            }
            next = walker.get_next_sibling(&child).ok();
        }
        Ok(())
    }
}

fn find_descendant(walker: &UITreeWalker, e: &UIElement, wanted: ControlType, depth: usize) -> Option<UIElement> {
    let mut next = walker.get_first_child(e).ok();
    while let Some(child) = next {
        if child.get_control_type().ok() == Some(wanted) {
            return Some(child);
        }
        if depth > 0
            && let Some(found) = find_descendant(walker, &child, wanted, depth - 1)
        {
            return Some(found);
        }
        next = walker.get_next_sibling(&child).ok();
    }
    None
}

fn find_named(walker: &UITreeWalker, e: &UIElement, name: &str, depth: usize) -> Option<UIElement> {
    let mut next = walker.get_first_child(e).ok();
    while let Some(child) = next {
        if child.get_name().is_ok_and(|n| n.trim().eq_ignore_ascii_case(name)) {
            return Some(child);
        }
        if depth > 0
            && let Some(found) = find_named(walker, &child, name, depth - 1)
        {
            return Some(found);
        }
        next = walker.get_next_sibling(&child).ok();
    }
    None
}
