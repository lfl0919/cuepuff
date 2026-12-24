//! macOS 辅助功能（AX）实现。需要「辅助功能」权限（与键鼠控制相同）。

use std::ptr::NonNull;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use objc2::rc::Retained;
use objc2_app_kit::{NSApplicationActivationOptions, NSApplicationActivationPolicy, NSRunningApplication, NSWorkspace};
use objc2_application_services::{AXCopyMultipleAttributeOptions, AXError, AXUIElement, AXValue, AXValueType};
use objc2_core_foundation::{CFArray, CFBoolean, CFNumber, CFRetained, CFString, CFType, CGPoint, CGSize, Type};

use super::MAX_ELEMENTS;
use super::types::*;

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
