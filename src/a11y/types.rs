//! 与平台无关的界面元素模型。这个文件不依赖本 crate 的其他模块，
//! 方便单独拿去做 Windows 目标的编译检查。

/// 屏幕逻辑坐标下的矩形
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub fn center(&self) -> (f64, f64) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }
}

/// 元素所在的区域
#[derive(Debug, Clone, PartialEq)]
pub enum Area {
    Window(String),
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    MenuBar,
    Menu(String),
    /// macOS 的 Dock / Windows 的任务栏
    Dock,
}

#[derive(Debug, Clone)]
pub struct Element {
    /// 从 1 开始的编号
    pub id: u32,
    /// 平台原始角色，如 AXButton / Button（调试和日志用）
    #[allow(dead_code)]
    pub role: String,
    /// 给模型看的中文类型，如「按钮」
    pub kind: String,
    pub name: String,
    pub value: Option<String>,
    pub frame: Option<Rect>,
    pub enabled: bool,
    pub area: Area,
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub app: String,
    pub frontmost: bool,
    pub elements: Vec<Element>,
    /// 元素太多被截断
    pub truncated: bool,
}

#[derive(Debug, Clone)]
pub struct AppInfo {
    pub name: String,
    pub frontmost: bool,
    pub windows: Vec<String>,
}

/// 对元素的操作
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// 按下：按钮、菜单项、链接、Dock 图标、复选框等
    Press,
    /// 设置输入框的值
    SetValue(String),
    /// 让元素获得焦点
    Focus,
    /// 打开元素的右键 / 弹出菜单
    ShowMenu,
    /// 把窗口提到最前（不切换前台应用）
    Raise,
}

impl Snapshot {
    /// 给模型看的元素清单
    pub fn describe(&self) -> String {
        let mut out = format!(
            "应用「{}」（{}）的界面元素，用 ui_act 按编号操作：\n",
            self.app,
            if self.frontmost { "前台" } else { "后台" }
        );
        let mut area: Option<&Area> = None;
        for e in &self.elements {
            if area != Some(&e.area) {
                area = Some(&e.area);
                out.push_str(&match &e.area {
                    Area::Window(t) => format!("## 窗口「{t}」\n"),
                    Area::MenuBar => "## 菜单栏（菜单内容用 ui_elements 的 menu 参数查看）\n".into(),
                    Area::Menu(path) => format!("## 菜单「{path}」\n"),
                    Area::Dock => "## Dock / 任务栏\n".into(),
                });
            }
            out.push_str(&format!("[{}] {}", e.id, e.kind));
            if !e.name.is_empty() {
                out.push_str(&format!("「{}」", e.name));
            }
            if let Some(v) = &e.value
                && !v.is_empty()
                && v != &e.name
            {
                out.push_str(&format!(" 值：{v}"));
            }
            if !e.enabled {
                out.push_str("（不可用）");
            }
            out.push('\n');
        }
        if self.truncated {
            out.push_str("……元素太多，只列出了前面一部分。目标不在其中时可以指定菜单，或改用截图。\n");
        }
        if self.elements.is_empty() {
            out.push_str("（没有读到元素：这个应用可能没有提供辅助功能信息，请改用截图和坐标操作）\n");
        }
        out
    }
}

/// 把元素文字截短，避免一个超长值占满上下文
pub fn short(text: &str, max: usize) -> String {
    let t: String = text.chars().take(max).collect();
    if text.chars().count() > max { format!("{t}…") } else { t }
}

/// 打开应用的结果
#[derive(Debug, Clone)]
pub struct Opened {
    /// 实际打开的应用名
    pub name: String,
    /// 之前的前台应用
    pub previous: Option<String>,
    /// 等到窗口了没有
    pub window: bool,
    /// 之前没运行，是这次启动的
    pub launched: bool,
}
