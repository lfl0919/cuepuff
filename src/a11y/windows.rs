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
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize};
use windows::Win32::UI::Shell::{
    BHID_EnumItems, FOLDERID_AppsFolder, IEnumShellItems, IShellItem, KF_FLAG_DEFAULT, SHGetKnownFolderItem, SIGDN,
    SIGDN_NORMALDISPLAY, SIGDN_PARENTRELATIVEPARSING, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, IsIconic, SW_RESTORE, SW_SHOWNORMAL, SetForegroundWindow, ShowWindow, SwitchToThisWindow,
};
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

use super::MAX_ELEMENTS;
use super::names::{Pick, pick, unsure_message};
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
    bring_to_front(&window)?;
    Ok(previous)
}

fn bring_to_front(window: &TopWindow) -> Result<()> {
    let Some(hwnd) = window.hwnd else { return Ok(window.element.set_focus()?) };
    // SAFETY: 窗口可能已经关闭，这几个调用对无效句柄只会失败
    unsafe {
        // 只还原最小化的窗口，最大化的保持原样
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        // 系统不许后台程序抢前台时（只在任务栏闪烁），改用和 alt+tab 相同的切换
        if !SetForegroundWindow(hwnd).as_bool() || GetForegroundWindow() != hwnd {
            SwitchToThisWindow(hwnd, true);
        }
    }
    Ok(())
}

/// 打开应用：没运行就从「所有应用」列表里启动，在运行就切到前台。
/// 不经过开始菜单搜索：搜索结果会带出文件名等私人内容，还可能被截进屏幕截图。
pub fn open(app: &str) -> Result<Opened> {
    let previous = frontmost_app();
    let auto = automation()?;
    let mut windows = top_windows(&auto)?;
    // 已经打开的窗口排在前面，同一个应用只留一个窗口
    let mut seen: Vec<Vec<String>> = Vec::new();
    windows.retain(|w| {
        let names = vec![app_name(w), w.process.clone()];
        let new = !seen.contains(&names);
        if new {
            seen.push(names);
        }
        new
    });
    let mut names = seen;
    let running = names.len();
    let mut ids = Vec::new();
    for (aliases, id) in installed()? {
        if !names[..running].iter().any(|n| same_app(n, &aliases)) {
            names.push(aliases);
            ids.push(id);
        }
    }
    let index = match pick(&names, app) {
        Pick::One(i) => i,
        Pick::Unsure(similar) => bail!(unsure_message(&names, &similar, app)),
    };
    let name = names[index][0].clone();
    if index < running {
        bring_to_front(&windows[index])?;
        std::thread::sleep(Duration::from_millis(300));
        return Ok(Opened { name, previous, window: true, launched: false });
    }

    let before: Vec<isize> = top_windows(&auto)?.iter().filter_map(|w| w.hwnd).map(|h| h.0 as isize).collect();
    launch(&ids[index - running]).map_err(|e| anyhow!("系统没能打开「{name}」：{e:#}"))?;
    let started = Instant::now();
    let mut window = false;
    while !window && started.elapsed() < Duration::from_secs(8) {
        std::thread::sleep(Duration::from_millis(200));
        let new = top_windows(&auto)?.into_iter().find(|w| {
            let fresh = w.hwnd.is_some_and(|h| !before.contains(&(h.0 as isize)));
            fresh && same_app(&[app_name(w), w.process.clone()], &names[index])
        });
        if let Some(w) = new {
            bring_to_front(&w)?;
            window = true;
        }
    }
    Ok(Opened { name, previous, window, launched: true })
}

fn same_app(a: &[String], b: &[String]) -> bool {
    a.iter().filter(|n| !n.is_empty()).any(|n| b.iter().any(|m| n.to_lowercase() == m.to_lowercase()))
}

/// 在单独的线程里调用系统外壳接口：它要求单线程套间，而读取界面元素用的是多线程套间
fn in_shell_thread<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    std::thread::spawn(move || {
        // SAFETY: 初始化和释放在同一个线程里成对调用；f 里的 COM 对象在释放之前已经销毁
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
        let result = f();
        unsafe { CoUninitialize() };
        result
    })
    .join()
    .map_err(|_| anyhow!("系统接口调用崩溃"))?
}

/// 「所有应用」列表：传统软件和商店应用都在里面。返回（名字和别名，启动用的编号）
pub fn installed() -> Result<Vec<(Vec<String>, String)>> {
    in_shell_thread(|| {
        let text = |item: &IShellItem, kind: SIGDN| -> Option<String> {
            // SAFETY: 返回的字符串由系统分配，用完按文档要求释放
            unsafe {
                let raw = item.GetDisplayName(kind).ok()?;
                let text = raw.to_string().ok();
                CoTaskMemFree(Some(raw.0 as *const _));
                text
            }
        };
        let mut out = Vec::new();
        // SAFETY: 标准的外壳列表读取，对象都由智能指针管理
        unsafe {
            let folder: IShellItem = SHGetKnownFolderItem(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None)?;
            let items: IEnumShellItems = folder.BindToHandler(None, &BHID_EnumItems)?;
            loop {
                let mut next = [None];
                if items.Next(&mut next, None).is_err() {
                    break;
                }
                let [Some(item)] = next else { break };
                let (Some(name), Some(id)) = (text(&item, SIGDN_NORMALDISPLAY), text(&item, SIGDN_PARENTRELATIVEPARSING))
                else {
                    continue;
                };
                // 列表里还混着卸载程序和网页链接
                let lower = name.to_lowercase();
                if lower.contains("uninstall") || lower.contains("卸载") || id.starts_with("http") {
                    continue;
                }
                let mut names = vec![name];
                names.extend(english_name(&id));
                out.push((names, id));
            }
        }
        Ok(out)
    })
}

/// 中文系统的列表里只有中文名，从编号里取出英文名：
/// `…\notepad.exe` → notepad，`Microsoft.WindowsCalculator_8wekyb3d8bbwe!App` → Calculator
fn english_name(id: &str) -> Option<String> {
    let name = match id.split_once('!') {
        Some((package, _)) => {
            let name = package.split('_').next()?.rsplit('.').next()?;
            name.strip_prefix("Windows").filter(|s| !s.is_empty()).unwrap_or(name)
        }
        None => id.rsplit('\\').next()?.strip_suffix(".exe")?,
    };
    Some(name.to_string())
}

fn launch(id: &str) -> Result<()> {
    let target = HSTRING::from(format!("shell:AppsFolder\\{id}"));
    in_shell_thread(move || {
        // SAFETY: 字符串在调用期间有效
        let code = unsafe { ShellExecuteW(None, w!("open"), &target, PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL) };
        // 按文档，大于 32 才算成功
        if code.0 as usize <= 32 { bail!("错误码 {}", code.0 as usize) }
        Ok(())
    })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn english_names_come_from_the_id() {
        for (id, name) in [
            (r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\notepad.exe", Some("notepad")),
            ("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App", Some("Calculator")),
            ("Microsoft.Paint_8wekyb3d8bbwe!App", Some("Paint")),
            ("Chrome", None),
        ] {
            assert_eq!(english_name(id).as_deref(), name, "{id}");
        }
    }

    /// 读真实的应用列表，再真的打开一个（云端也会运行）
    #[test]
    #[ignore]
    fn open_app_round_trip() {
        let apps = installed().unwrap();
        println!("{} 个应用：{:?}", apps.len(), apps.iter().take(60).collect::<Vec<_>>());
        assert!(apps.len() > 5);
        let app = std::env::var("OPEN_APP").unwrap_or("notepad".into());
        let first = open(&app).unwrap();
        println!("{first:?}");
        assert!(first.launched && first.window);
        // 再打开一次：应该切到已有的窗口，不会多开一个
        let again = open(&app).unwrap();
        println!("{again:?}，前台：{:?}", frontmost_app());
        assert!(!again.launched);
    }
}
