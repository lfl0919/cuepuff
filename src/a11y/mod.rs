//! 读取和操作界面元素：macOS 用辅助功能 API（AX），Windows 用 UI Automation（UIA）。
//!
//! 和截图看图相比，这里拿到的是系统给出的精确元素：类型、名字、值、边框，并且可以直接
//! 「按下」「填值」，不用估坐标。很多操作对 **后台应用** 也有效，不需要切到前台、不动鼠标键盘。
//!
//! 每次读取得到一份快照，元素按 1、2、3… 编号；`perform` 按编号操作最近一份快照里的元素。

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as backend;

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
use windows as backend;

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod unsupported;
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
use unsupported as backend;

mod names;
pub mod types;

use std::sync::Mutex;

use anyhow::{Result, anyhow};

pub use types::*;

/// 一份快照最多保留的元素数
pub const MAX_ELEMENTS: usize = 150;

struct Cache {
    snapshot: Snapshot,
    handles: Vec<backend::Handle>,
}

static CACHE: Mutex<Option<Cache>> = Mutex::new(None);

/// 列出正在运行的、有界面的应用
pub fn list_apps() -> Result<Vec<AppInfo>> {
    backend::list_apps()
}

/// 读取一个应用的界面元素（`app` 为空表示前台应用；前台时附带 Dock / 任务栏）。
/// `menu` 指定时只列该菜单下的菜单项，如 "Run" 或 "Run/Debugging Actions"。
pub fn snapshot(app: Option<&str>, menu: Option<&str>) -> Result<Snapshot> {
    let (snapshot, handles) = backend::snapshot(app, menu)?;
    *CACHE.lock().unwrap() = Some(Cache { snapshot: snapshot.clone(), handles });
    Ok(snapshot)
}

/// 最近一份快照（画编号标注用）
pub fn last_snapshot() -> Option<Snapshot> {
    CACHE.lock().unwrap().as_ref().map(|c| c.snapshot.clone())
}

/// 按编号操作最近一份快照里的元素
pub fn perform(id: u32, action: &Action) -> Result<String> {
    let cache = CACHE.lock().unwrap();
    let cache = cache.as_ref().ok_or_else(|| anyhow!("还没有读取过界面元素，先调用 ui_elements"))?;
    let index = (id as usize).checked_sub(1).filter(|i| *i < cache.handles.len());
    let index = index.ok_or_else(|| anyhow!("没有编号 {id} 的元素（最近一次读取共 {} 个）", cache.handles.len()))?;
    let element = &cache.snapshot.elements[index];
    backend::perform(&cache.handles[index], element, action)
}

/// 按编号取元素（给鼠标点击用：取中心点）
pub fn element(id: u32) -> Option<Element> {
    let cache = CACHE.lock().unwrap();
    cache.as_ref()?.snapshot.elements.get((id as usize).checked_sub(1)?).cloned()
}

/// 把应用切到前台；返回之前的前台应用名（用于做完后切回）
pub fn activate(app: &str) -> Result<Option<String>> {
    backend::activate(app)
}

/// 按名字打开应用；已经在运行就切到前台。会等窗口出现，最多约 8 秒
pub fn open(app: &str) -> Result<Opened> {
    backend::open(app)
}

/// 当前前台应用名
pub fn frontmost_app() -> Option<String> {
    backend::frontmost_app()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 带编号标注的截图预览（手动运行：cargo test preview_marks -- --ignored --nocapture）
    #[test]
    #[ignore]
    fn preview_marks() {
        use base64::Engine;
        let mut c = crate::computer::Computer::new(1280, crate::config::CoordMode::Pixel);
        for (name, act) in [("front", None), ("calc", Some("计算器"))] {
            let action = crate::llm::ComputerAction::Screenshot { marks: true, app: act.map(String::from) };
            match c.execute(&action).unwrap() {
                crate::llm::ToolOutput::Image(shot) => {
                    let bytes = base64::engine::general_purpose::STANDARD.decode(shot.jpeg_base64).unwrap();
                    std::fs::write(format!("/tmp/marks-{name}.jpg"), bytes).unwrap();
                    println!("=== {name} {}x{}\n{}", shot.width, shot.height, shot.caption.unwrap_or_default().lines().take(30).collect::<Vec<_>>().join("\n"));
                }
                _ => println!("{name}: 不是图片"),
            }
        }
    }

    /// 真的打开一个应用（手动运行：OPEN_APP=计算器 cargo test open_real_app -- --ignored --nocapture）
    #[test]
    #[ignore]
    fn open_real_app() {
        let t = std::time::Instant::now();
        println!("{:?}\n用时 {:?}", open(&std::env::var("OPEN_APP").unwrap()), t.elapsed());
    }

    /// 只读探测真实应用（需要辅助功能权限，手动运行：cargo test probe_real_apps -- --ignored --nocapture）
    #[test]
    #[ignore]
    fn probe_real_apps() {
        let t = std::time::Instant::now();
        let apps = list_apps().unwrap();
        println!("应用 {} 个（{:?}）：{}", apps.len(), t.elapsed(), apps.iter().map(|a| format!("{}{}", a.name, if a.frontmost { "*" } else { "" })).collect::<Vec<_>>().join("、"));
        for (app, menu) in [(Some("IntelliJ IDEA"), Some("Run")), (Some("IntelliJ IDEA"), None), (None, None)] {
            let t = std::time::Instant::now();
            match snapshot(app, menu) {
                Ok(s) => {
                    let text = s.describe();
                    println!("\n=== {:?} menu={:?}：{} 个元素，用时 {:?}，截断={}\n{}", app, menu, s.elements.len(), t.elapsed(), s.truncated, text.lines().take(25).collect::<Vec<_>>().join("\n"));
                }
                Err(e) => println!("\n=== {:?} menu={:?} 失败：{e:#}", app, menu),
            }
        }
    }
}
