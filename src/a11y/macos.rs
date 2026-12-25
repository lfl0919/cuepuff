//! macOS 辅助功能（AX）实现。需要「辅助功能」权限（与键鼠控制相同）。

use std::ptr::NonNull;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use objc2::rc::Retained;
use objc2_app_kit::{
    NSApplicationActivationOptions, NSApplicationActivationPolicy, NSRunningApplication, NSWorkspace,
    NSWorkspaceOpenConfiguration,
};
use objc2_application_services::{AXCopyMultipleAttributeOptions, AXError, AXUIElement, AXValue, AXValueType};
use objc2::runtime::AnyObject;
use objc2_foundation::{NSDictionary, NSError, NSFileManager, NSString, NSURL};
use objc2_core_foundation::{CFArray, CFBoolean, CFNumber, CFRetained, CFString, CFType, CGPoint, CGSize, Type};

use super::names::{Pick, pick, unsure_message};
use super::types::*;
use super::MAX_ELEMENTS;

/// 快照里元素的原生句柄
pub struct Handle(CFRetained<AXUIElement>);
// SAFETY: AXUIElement 是跨进程的不可变引用，苹果文档允许在任意线程使用
unsafe impl Send for Handle {}

/// 遍历上限：访问的节点数、深度和耗时，防止复杂窗口（浏览器、IDE）卡住
const MAX_NODES: usize = 3000;
const MAX_DEPTH: usize = 40;
const TIME_BUDGET: Duration = Duration::from_secs(2);

/// 一次批量读取的属性
const ATTRS: [&str; 9] = [
    "AXRole",
    "AXSubrole",
    "AXTitle",
    "AXDescription",
    "AXValue",
    "AXPosition",
    "AXSize",
    "AXEnabled",
    "AXChildren",
];

pub fn list_apps() -> Result<Vec<AppInfo>> {
    let apps = NSWorkspace::sharedWorkspace().runningApplications();
    let mut out = Vec::new();
    for app in apps.iter() {
        if app.activationPolicy() != NSApplicationActivationPolicy::Regular {
            continue;
        }
        let Some(name) = app.localizedName().map(|n| n.to_string()) else { continue };
        let ax = unsafe { AXUIElement::new_application(app.processIdentifier()) };
        set_timeout(&ax);
        let windows = children_of(&ax, "AXWindows")
            .iter()
            .filter_map(|w| string_attr(w, "AXTitle"))
            .filter(|t| !t.is_empty())
            .collect();
        out.push(AppInfo { name, frontmost: app.isActive(), windows });
    }
    Ok(out)
}

pub fn frontmost_app() -> Option<String> {
    NSWorkspace::sharedWorkspace().frontmostApplication()?.localizedName().map(|n| n.to_string())
}

pub fn activate(app: &str) -> Result<Option<String>> {
    let previous = frontmost_app();
    let target = find_app(Some(app))?;
    #[allow(deprecated)]
    target.activateWithOptions(NSApplicationActivationOptions::ActivateIgnoringOtherApps);
    Ok(previous)
}

/// 打开应用：没运行就直接请系统启动，在运行就切到前台（没有窗口时会像点 Dock 图标那样新开一个）。
/// 不经过聚焦搜索：搜索结果会带出备忘录、文件名等私人内容，还可能被截进屏幕截图。
pub fn open(app: &str) -> Result<Opened> {
    let previous = frontmost_app();
    // 在运行的排在前面，同名时优先选它
    let mut names = Vec::new();
    let mut paths = Vec::new();
    for running in NSWorkspace::sharedWorkspace().runningApplications().iter() {
        let path = running.bundleURL().and_then(|u| u.path()).map(|p| p.to_string());
        if let Some(path) = path
            && running.activationPolicy() == NSApplicationActivationPolicy::Regular
        {
            let shown = running.localizedName().map(|n| n.to_string());
            names.push(shown.into_iter().chain(app_names(&path)).collect());
            paths.push(path);
        }
    }
    let running = paths.len();
    for path in installed() {
        if !paths.contains(&path) {
            let shown = NSFileManager::defaultManager().displayNameAtPath(&NSString::from_str(&path)).to_string();
            names.push([shown.trim_end_matches(".app").to_string()].into_iter().chain(app_names(&path)).collect());
            paths.push(path);
        }
    }
    let index = match pick(&names, app) {
        Pick::One(i) => i,
        Pick::Unsure(similar) => bail!(unsure_message(&names, &similar, app)),
    };
    let name = names[index][0].clone();
    let target = launch(&paths[index]).map_err(|e| anyhow!("系统没能打开「{name}」：{e}"))?;
    let window = wait_for_window(&target);
    // 用系统正在显示的名字，之后按这个名字读取界面一定找得到
    let name = target.localizedName().map_or(name, |n| n.to_string());
    Ok(Opened { name, previous, window, launched: index >= running })
}

/// 应用的文件名和自带的中英文名。系统给的显示名只有一种语言，
/// 而用户说「计算器」还是 Calculator 都应该能找到
fn app_names(path: &str) -> Vec<String> {
    let path = std::path::Path::new(path);
    let mut names: Vec<String> = path.file_stem().map(|s| s.to_string_lossy().to_string()).into_iter().collect();
    let resources = path.join("Contents/Resources");
    let read = |file: std::path::PathBuf| {
        let url = NSURL::fileURLWithPath(&NSString::from_str(&file.to_string_lossy()));
        // SAFETY: 只读取属性列表文件，不存在或格式不对时返回错误
        unsafe { NSDictionary::<NSString, AnyObject>::dictionaryWithContentsOfURL_error(&url) }.ok()
    };
    // 系统应用把所有语言放在一个文件里，其他应用一种语言一个文件夹
    let table = read(resources.join("InfoPlist.loctable"));
    for lang in ["zh_CN", "zh-Hans", "zh-CN", "en", "English"] {
        let strings = match &table {
            Some(t) => t.objectForKey(&NSString::from_str(lang)).and_then(|v| v.downcast::<NSDictionary>().ok()),
            // SAFETY: 键值类型在取出时逐个检查
            None => read(resources.join(format!("{lang}.lproj/InfoPlist.strings"))).map(|d| unsafe { Retained::cast_unchecked(d) }),
        };
        let Some(strings) = strings else { continue };
        for key in ["CFBundleDisplayName", "CFBundleName"] {
            let name = strings.objectForKey(&NSString::from_str(key)).and_then(|v| v.downcast::<NSString>().ok());
            if let Some(name) = name.map(|n| n.to_string())
                && !names.contains(&name)
            {
                names.push(name);
            }
        }
    }
    names
}

/// 装在常规位置的应用，文件夹里的也算（只往下看一层）
fn installed() -> Vec<String> {
    let home = std::env::var("HOME").unwrap_or_default();
    let mut out = Vec::new();
    let mut scan = |dir: &std::path::Path, nested: bool| {
        let mut folders = Vec::new();
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "app") {
                out.push(path.to_string_lossy().to_string());
            } else if nested && path.is_dir() {
                folders.push(path);
            }
        }
        folders
    };
    for dir in [
        "/Applications",
        "/System/Applications",
        "/System/Cryptexes/App/System/Applications",
        "/System/Library/CoreServices/Applications",
        &format!("{home}/Applications"),
    ] {
        for folder in scan(std::path::Path::new(dir), true) {
            scan(&folder, false);
        }
    }
    out
}

/// 请系统启动应用并切到前台，等它答复
fn launch(path: &str) -> Result<Retained<NSRunningApplication>, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let done = block2::RcBlock::new(move |app: *mut NSRunningApplication, error: *mut NSError| {
        // SAFETY: 系统保证回调期间两个指针要么为空要么有效；retain 后可以带出去
        let result = match unsafe { Retained::retain(app) } {
            Some(app) => Ok(app),
            None => Err(unsafe { error.as_ref() }.map_or("未知原因".into(), |e| e.localizedDescription().to_string())),
        };
        let _ = tx.send(result);
    });
    let config = NSWorkspaceOpenConfiguration::configuration();
    config.setActivates(true);
    let url = NSURL::fileURLWithPath(&NSString::from_str(path));
    NSWorkspace::sharedWorkspace().openApplicationAtURL_configuration_completionHandler(&url, &config, Some(&done));
    rx.recv_timeout(Duration::from_secs(20)).unwrap_or_else(|_| Err("等了 20 秒还没有反应".into()))
}

/// 等应用到前台并出现窗口。返回有没有等到窗口（有的应用本来就没有窗口）
fn wait_for_window(app: &NSRunningApplication) -> bool {
    let ax = unsafe { AXUIElement::new_application(app.processIdentifier()) };
    set_timeout(&ax);
    let started = Instant::now();
    let mut nudged = false;
    while started.elapsed() < Duration::from_secs(8) {
        let front = attr(&ax, "AXFrontmost").and_then(|v| v.downcast::<CFBoolean>().ok()).is_some_and(|b| b.as_bool());
        if front && !children_of(&ax, "AXWindows").is_empty() {
            return true;
        }
        if !front && !nudged && started.elapsed() > Duration::from_secs(2) {
            nudged = true;
            #[allow(deprecated)]
            app.activateWithOptions(NSApplicationActivationOptions::ActivateIgnoringOtherApps);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

pub fn snapshot(app: Option<&str>, menu: Option<&str>) -> Result<(Snapshot, Vec<Handle>)> {
    let running = find_app(app)?;
    let name = running.localizedName().map(|n| n.to_string()).unwrap_or_default();
    let frontmost = running.isActive();
    let root = unsafe { AXUIElement::new_application(running.processIdentifier()) };
    set_timeout(&root);

    let mut walker = Walker::new();
    match menu {
        Some(path) => walker.menu(&root, path)?,
        None => {
            // 主窗口优先，其余窗口在后
            let mut windows = children_of(&root, "AXWindows");
            if let Some(focused) = element_attr(&root, "AXFocusedWindow") {
                windows.retain(|w| !CFType::eq(w, &focused));
                windows.insert(0, focused);
            }
            for w in windows.iter().take(3) {
                let title = string_attr(w, "AXTitle").unwrap_or_default();
                walker.walk(w, &Area::Window(title), 0);
            }
            // 顶层菜单名（菜单内容按需用 menu 参数读取）
            if let Some(bar) = element_attr(&root, "AXMenuBar") {
                for item in children_of(&bar, "AXChildren") {
                    walker.add_menu_title(&item);
                }
            }
            if frontmost {
                walker.dock();
            }
        }
    }
    if walker.elements.is_empty() && !is_trusted() {
        bail!("没有「辅助功能」权限，无法读取界面元素");
    }
    let truncated = walker.truncated;
    let (elements, handles) = walker.finish();
    Ok((Snapshot { app: name, frontmost, elements, truncated }, handles))
}

pub fn perform(handle: &Handle, element: &Element, action: &Action) -> Result<String> {
    let e = &handle.0;
    let (what, err) = match action {
        Action::Press => ("按下", unsafe { e.perform_action(&CFString::from_str("AXPress")) }),
        Action::ShowMenu => ("打开菜单", unsafe { e.perform_action(&CFString::from_str("AXShowMenu")) }),
        Action::Raise => ("提到最前", unsafe { e.perform_action(&CFString::from_str("AXRaise")) }),
        Action::Focus => {
            let yes: &CFType = CFBoolean::new(true);
            ("聚焦", unsafe { e.set_attribute_value(&CFString::from_str("AXFocused"), yes) })
        }
        Action::SetValue(v) => {
            let value = CFString::from_str(v);
            ("填入", unsafe { e.set_attribute_value(&CFString::from_str("AXValue"), &value) })
        }
    };
    if err != AXError::Success {
        return Err(anyhow!(
            "{what}「{}」失败（AX 错误 {}）。这个元素可能不支持该操作，可以改用鼠标点击它的位置",
            element.name,
            err.0
        ));
    }
    Ok(format!("已{what}{}「{}」", element.kind, element.name))
}

fn find_app(name: Option<&str>) -> Result<Retained<NSRunningApplication>> {
    let ws = NSWorkspace::sharedWorkspace();
    match name {
        None => ws.frontmostApplication().ok_or_else(|| anyhow!("没有前台应用")),
        Some(name) => {
            let wanted = name.to_lowercase();
            let apps = ws.runningApplications();
            let candidates: Vec<_> = apps
                .iter()
                .filter(|a| a.activationPolicy() == NSApplicationActivationPolicy::Regular)
                .collect();
            let by = |exact: bool| {
                candidates.iter().find(|a| {
                    let n = a.localizedName().map(|n| n.to_string().to_lowercase()).unwrap_or_default();
                    if exact { n == wanted } else { n.contains(&wanted) || wanted.contains(&n) && !n.is_empty() }
                })
            };
            by(true)
                .or_else(|| by(false))
                .cloned()
                .ok_or_else(|| anyhow!("没有找到正在运行的应用「{name}」，可以先用 ui_apps 查看"))
        }
    }
}

fn is_trusted() -> bool {
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> bool;
    }
    unsafe { AXIsProcessTrusted() }
}

fn set_timeout(e: &AXUIElement) {
    // 对方应用卡住时不要拖住我们
    unsafe { e.set_messaging_timeout(1.0) };
}

// ---------------- 读取属性 ----------------

fn attr(e: &AXUIElement, name: &str) -> Option<CFRetained<CFType>> {
    let mut out: *const CFType = std::ptr::null();
    let err = unsafe { e.copy_attribute_value(&CFString::from_str(name), NonNull::from(&mut out)) };
    if err != AXError::Success || out.is_null() {
        return None;
    }
    Some(unsafe { CFRetained::from_raw(NonNull::new_unchecked(out as *mut CFType)) })
}

fn string_attr(e: &AXUIElement, name: &str) -> Option<String> {
    attr(e, name).and_then(|v| cf_to_string(&v))
}

fn element_attr(e: &AXUIElement, name: &str) -> Option<CFRetained<AXUIElement>> {
    attr(e, name)?.downcast::<AXUIElement>().ok()
}

fn children_of(e: &AXUIElement, name: &str) -> Vec<CFRetained<AXUIElement>> {
    attr(e, name).map(|v| elements_in(&v)).unwrap_or_default()
}

fn elements_in(v: &CFType) -> Vec<CFRetained<AXUIElement>> {
    let Some(array) = v.downcast_ref::<CFArray>() else { return Vec::new() };
    (0..array.len())
        .filter_map(|i| {
            // SAFETY: 下标在范围内；数组元素都是 CF 对象，按 CFType 取出后再判断具体类型
            let item: &CFType = unsafe { &*(array.value_at_index(i as isize) as *const CFType) };
            item.downcast_ref::<AXUIElement>().map(|e| e.retain())
        })
        .collect()
}

fn cf_to_string(v: &CFType) -> Option<String> {
    if let Some(s) = v.downcast_ref::<CFString>() {
        return Some(s.to_string());
    }
    if let Some(n) = v.downcast_ref::<CFNumber>() {
        return n.as_f64().map(|f| if f.fract() == 0.0 { format!("{}", f as i64) } else { f.to_string() });
    }
    if let Some(b) = v.downcast_ref::<CFBoolean>() {
        return Some(if b.as_bool() { "是".into() } else { "否".into() });
    }
    None
}

fn point_of(v: &CFType) -> Option<CGPoint> {
    let ax = v.downcast_ref::<AXValue>()?;
    let mut p = CGPoint { x: 0.0, y: 0.0 };
    unsafe { ax.value(AXValueType::CGPoint, NonNull::from(&mut p).cast()) }.then_some(p)
}

fn size_of(v: &CFType) -> Option<CGSize> {
    let ax = v.downcast_ref::<AXValue>()?;
    let mut s = CGSize { width: 0.0, height: 0.0 };
    unsafe { ax.value(AXValueType::CGSize, NonNull::from(&mut s).cast()) }.then_some(s)
}

/// 一个节点的批量属性
struct Info {
    role: String,
    subrole: String,
    title: String,
    description: String,
    value: Option<String>,
    frame: Option<Rect>,
    enabled: bool,
    children: Vec<CFRetained<AXUIElement>>,
}

fn info(e: &AXUIElement) -> Option<Info> {
    let names: Vec<CFRetained<CFString>> = ATTRS.iter().map(|a| CFString::from_str(a)).collect();
    let array = CFArray::from_retained_objects(&names);
    let mut out: *const CFArray = std::ptr::null();
    let err = unsafe {
        e.copy_multiple_attribute_values(
            array.as_opaque(),
            AXCopyMultipleAttributeOptions::empty(),
            NonNull::from(&mut out),
        )
    };
    if err != AXError::Success || out.is_null() {
        return None;
    }
    let values: CFRetained<CFArray> = unsafe { CFRetained::from_raw(NonNull::new_unchecked(out as *mut CFArray)) };
    let get = |i: usize| -> Option<&CFType> {
        if i >= values.len() {
            return None;
        }
        // SAFETY: 下标在范围内；数组元素都是 CF 对象
        let item: &CFType = unsafe { &*(values.value_at_index(i as isize) as *const CFType) };
        // 缺失的属性返回的是「错误类型」的 AXValue
        match item.downcast_ref::<AXValue>() {
            Some(v) if unsafe { v.r#type() } == AXValueType::AXError => None,
            _ => Some(item),
        }
    };
    let text = |i: usize| get(i).and_then(cf_to_string).unwrap_or_default();
    let frame = match (get(5).and_then(point_of), get(6).and_then(size_of)) {
        (Some(p), Some(s)) if s.width > 0.0 && s.height > 0.0 => {
            Some(Rect { x: p.x, y: p.y, w: s.width, h: s.height })
        }
        _ => None,
    };
    Some(Info {
        role: text(0),
        subrole: text(1),
        title: text(2),
        description: text(3),
        value: get(4).and_then(cf_to_string),
        frame,
        enabled: get(7).and_then(|v| v.downcast_ref::<CFBoolean>().map(|b| b.as_bool())).unwrap_or(true),
        children: get(8).map(elements_in).unwrap_or_default(),
    })
}

// ---------------- 遍历 ----------------

/// 角色 → 给模型看的类型；None 表示不是要列出的元素（只继续往下找）
fn kind_of(role: &str, subrole: &str) -> Option<&'static str> {
    Some(match (role, subrole) {
        (_, "AXSearchField") => "搜索框",
        (_, "AXTabButton") => "标签页",
        (_, "AXCloseButton") => "关闭按钮",
        (_, "AXMinimizeButton") => "最小化按钮",
        (_, "AXFullScreenButton") | (_, "AXZoomButton") => "缩放按钮",
        ("AXButton", _) => "按钮",
        ("AXMenuButton", _) => "菜单按钮",
        ("AXPopUpButton", _) => "下拉框",
        ("AXComboBox", _) => "组合框",
        ("AXCheckBox", _) => "复选框",
        ("AXRadioButton", _) => "单选框",
        ("AXTextField", _) => "输入框",
        ("AXTextArea", _) => "文本区",
        ("AXLink", _) => "链接",
        ("AXSlider", _) => "滑块",
        ("AXIncrementor", _) => "步进器",
        ("AXDisclosureTriangle", _) => "展开按钮",
        ("AXMenuItem", _) => "菜单项",
        ("AXMenuBarItem", _) => "菜单",
        ("AXDockItem", _) => "Dock 图标",
        ("AXCell", _) | ("AXRow", _) => "列表项",
        ("AXStaticText", _) => "文字",
        _ => return None,
    })
}

struct Walker {
    started: Instant,
    visited: usize,
    truncated: bool,
    elements: Vec<Element>,
    handles: Vec<Handle>,
    static_texts: usize,
}

impl Walker {
    fn new() -> Self {
        Self { started: Instant::now(), visited: 0, truncated: false, elements: Vec::new(), handles: Vec::new(), static_texts: 0 }
    }

    fn full(&mut self) -> bool {
        if self.elements.len() >= MAX_ELEMENTS || self.visited >= MAX_NODES || self.started.elapsed() > TIME_BUDGET {
            self.truncated = true;
        }
        self.truncated
    }

    #[allow(clippy::too_many_arguments)]
    fn push(&mut self, e: &AXUIElement, kind: &str, role: &str, name: String, value: Option<String>, frame: Option<Rect>, enabled: bool, area: Area) {
        self.elements.push(Element {
            id: self.elements.len() as u32 + 1,
            role: role.to_string(),
            kind: kind.to_string(),
            name: short(&name, 60),
            value: value.map(|v| short(&v, 80)),
            frame,
            enabled,
            area,
        });
        self.handles.push(Handle(e.retain()));
    }

    fn walk(&mut self, e: &AXUIElement, area: &Area, depth: usize) {
        if depth > MAX_DEPTH || self.full() {
            return;
        }
        self.visited += 1;
        let Some(i) = info(e) else { return };
        if let Some(kind) = kind_of(&i.role, &i.subrole) {
            let name = [&i.title, &i.description].into_iter().find(|s| !s.is_empty()).cloned().unwrap_or_default();
            // 文字只取有内容的，且限制数量；其他元素需要在屏幕上可见
            let is_text = i.role == "AXStaticText";
            let useful = if is_text {
                i.value.as_deref().is_some_and(|v| !v.trim().is_empty()) && self.static_texts < 40
            } else {
                i.frame.is_some()
            };
            if useful && i.role != "AXRow" {
                if is_text {
                    self.static_texts += 1;
                }
                let (name, value) = if is_text { (i.value.clone().unwrap_or_default(), None) } else { (name, i.value.clone()) };
                self.push(e, kind, &i.role, name, value, i.frame, i.enabled, area.clone());
            }
            // 按钮、输入框之类的内部不用再往下找
            if !matches!(i.role.as_str(), "AXRow" | "AXCell" | "AXStaticText") {
                return;
            }
        }
        for child in &i.children {
            self.walk(child, area, depth + 1);
            if self.full() {
                return;
            }
        }
    }

    fn add_menu_title(&mut self, item: &AXUIElement) {
        let Some(title) = string_attr(item, "AXTitle").filter(|t| !t.is_empty() && t != "Apple") else { return };
        let enabled = attr(item, "AXEnabled").and_then(|v| v.downcast_ref::<CFBoolean>().map(|b| b.as_bool())).unwrap_or(true);
        self.push(item, "菜单", "AXMenuBarItem", title, None, None, enabled, Area::MenuBar);
    }

    /// 列出菜单项。path 如 "Run" 或 "Run/Debugging Actions"
    fn menu(&mut self, root: &AXUIElement, path: &str) -> Result<()> {
        let bar = element_attr(root, "AXMenuBar").ok_or_else(|| anyhow!("这个应用没有菜单栏"))?;
        let mut items = children_of(&bar, "AXChildren");
        let mut menu_items = Vec::new();
        for (depth, part) in path.split('/').map(str::trim).filter(|p| !p.is_empty()).enumerate() {
            let found = items
                .iter()
                .find(|i| string_attr(i, "AXTitle").is_some_and(|t| t.eq_ignore_ascii_case(part)))
                .cloned()
                .ok_or_else(|| {
                    let names: Vec<String> = items.iter().filter_map(|i| string_attr(i, "AXTitle")).filter(|t| !t.is_empty()).collect();
                    anyhow!("没有找到菜单「{part}」，这一层有：{}", names.join("、"))
                })?;
            // 菜单项的子菜单在 AXChildren[0]（AXMenu）里
            let submenu = children_of(&found, "AXChildren").into_iter().next();
            menu_items = submenu.map(|m| children_of(&m, "AXChildren")).unwrap_or_default();
            items = menu_items.clone();
            let _ = depth;
        }
        for item in &menu_items {
            if self.full() {
                break;
            }
            let Some(i) = info(item) else { continue };
            if i.title.is_empty() {
                continue; // 分隔线
            }
            let has_submenu = !i.children.is_empty();
            let name = if has_submenu { format!("{} ▸", i.title) } else { i.title.clone() };
            self.push(item, "菜单项", &i.role, name, None, i.frame, i.enabled, Area::Menu(path.to_string()));
        }
        Ok(())
    }

    fn dock(&mut self) {
        let apps = NSRunningApplication::runningApplicationsWithBundleIdentifier(&objc2_foundation::NSString::from_str("com.apple.dock"));
        let Some(dock) = apps.iter().next() else { return };
        let root = unsafe { AXUIElement::new_application(dock.processIdentifier()) };
        set_timeout(&root);
        for list in children_of(&root, "AXChildren") {
            for item in children_of(&list, "AXChildren") {
                if self.full() {
                    return;
                }
                let Some(i) = info(&item) else { continue };
                if i.role == "AXDockItem" && !i.title.is_empty() && i.subrole == "AXApplicationDockItem" {
                    self.push(&item, "Dock 图标", &i.role, i.title.clone(), None, i.frame, true, Area::Dock);
                }
            }
        }
    }

    fn finish(self) -> (Vec<Element>, Vec<Handle>) {
        (self.elements, self.handles)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 不管系统是什么语言，中英文名都要能找到系统自带的应用
    #[test]
    fn finds_apps_by_either_name() {
        let paths = installed();
        let names: Vec<_> = paths.iter().map(|p| app_names(p)).collect();
        for (zh, en) in [("计算器", "Calculator"), ("文本编辑", "TextEdit"), ("备忘录", "Notes"), ("系统设置", "System Settings"), ("日历", "Calendar")] {
            let Pick::One(a) = pick(&names, zh) else { panic!("没有找到{zh}") };
            let Pick::One(b) = pick(&names, en) else { panic!("没有找到 {en}") };
            assert_eq!(paths[a], paths[b]);
        }
    }
}
