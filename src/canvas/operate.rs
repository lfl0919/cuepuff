//! Agent 直接操作自己画的界面：点击和按键送进那个窗口，画面也从窗口直接取，
//! 不动用户的鼠标键盘，不抢焦点，窗口被挡住也行。用户可以同时照常使用。
//!
//! 工具保存的内容还可以直接读写，不需要打开窗口。

use std::time::Duration;

use serde::{Deserialize, Serialize};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, SharedString};

use super::Canvas;

/// 每个动作之间留给界面刷新的时间
const STEP: Duration = Duration::from_millis(60);
/// 最后等动画和脚本结束再截图
const SETTLE: Duration = Duration::from_millis(350);
const MAX_ACTIONS: usize = 40;
const MAX_WAIT_SECS: f64 = 10.0;
const MAX_DATA_CHARS: usize = 12_000;

/// `panel` 工具的参数
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PanelRequest {
    pub id: String,
    pub actions: Vec<PanelAction>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PanelAction {
    /// click / type / key / scroll / wait / data / set / list_add / list_set / list_remove / source
    #[serde(rename = "do")]
    pub action: String,
    /// 截图里的坐标；交给界面线程前已换算成 0～1 的比例
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub y: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// data 类动作的键名，或 key 动作的按键名
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seconds: Option<f64>,
}

impl PanelAction {
    /// 只读写保存的内容，不需要窗口
    fn is_data(&self) -> bool {
        matches!(self.action.as_str(), "data" | "set" | "list_add" | "list_set" | "list_remove")
    }
}

/// 操作之后的窗口画面
pub struct Snapshot {
    pub image: image::RgbaImage,
    /// 点击过的位置（比例），画标记用
    pub clicks: Vec<(f64, f64)>,
}

#[derive(Default)]
pub struct Operated {
    pub notes: Vec<String>,
    /// 窗口没打开时为空
    pub snapshot: Option<Snapshot>,
}

/// 在界面线程里等待
async fn pause(time: Duration) {
    let (tx, rx) = tokio::sync::oneshot::channel();
    slint::Timer::single_shot(time, move || {
        let _ = tx.send(());
    });
    let _ = rx.await;
}

impl Canvas {
    /// 依次执行动作。每一步都重新找窗口：用户可能中途把它关掉。
    pub async fn operate(&self, req: &PanelRequest) -> Result<Operated, String> {
        if req.actions.len() > MAX_ACTIONS {
            return Err(format!("一次最多 {MAX_ACTIONS} 个动作"));
        }
        let open = || self.with_window(&req.id, |_| ()).is_some();
        let was_open = open();
        if !was_open && (req.actions.is_empty() || !req.actions.iter().all(PanelAction::is_data)) {
            return Err(format!("界面「{}」没有打开。工具箱里的先用 toolbox open 打开", req.id));
        }
        let mut done = Operated::default();
        let mut clicks = Vec::new();
        for (n, a) in req.actions.iter().enumerate() {
            if was_open && !open() {
                return Err(format!("第 {} 步时窗口已经被关掉了", n + 1));
            }
            let note = if a.is_data() { self.edit_data(&req.id, a)? } else { self.act(&req.id, a, &mut clicks).await? };
            done.notes.extend(note);
        }
        if was_open {
            pause(SETTLE).await;
            // 有的界面跑脚本要更久，等它算完再看
            for _ in 0..50 {
                if !self.is_running(&req.id) {
                    break;
                }
                pause(Duration::from_millis(100)).await;
            }
            // 收回悬停效果，不影响用户正在看的样子
            self.dispatch(&req.id, [WindowEvent::PointerExited]);
            let pixels = self.with_window(&req.id, |w| w.take_snapshot()).ok_or("窗口已经被关掉了")?;
            let pixels = pixels.map_err(|e| format!("取窗口画面失败：{e}"))?;
            let image = image::RgbaImage::from_raw(pixels.width(), pixels.height(), pixels.as_bytes().to_vec())
                .ok_or("窗口画面是空的")?;
            done.snapshot = Some(Snapshot { image, clicks });
        }
        Ok(done)
    }

    async fn act(&self, id: &str, a: &PanelAction, clicks: &mut Vec<(f64, f64)>) -> Result<Option<String>, String> {
        let position = || {
            let (x, y) = a.x.zip(a.y).ok_or("缺少 x、y")?;
            let size = self.with_window(id, |w| w.size().to_logical(w.scale_factor())).ok_or("窗口已经被关掉了")?;
            Ok::<_, String>(((x, y), LogicalPosition::new(x as f32 * size.width, y as f32 * size.height)))
        };
        let button = PointerEventButton::Left;
        match a.action.as_str() {
            "click" => {
                let (at, position) = position()?;
                clicks.push(at);
                self.dispatch(id, [WindowEvent::PointerMoved { position }, WindowEvent::PointerPressed { position, button }]);
                pause(Duration::from_millis(30)).await;
                self.dispatch(id, [WindowEvent::PointerReleased { position, button }]);
            }
            "scroll" => {
                let (_, position) = position()?;
                let delta_y = -a.value.as_deref().and_then(|v| v.parse().ok()).unwrap_or(200.0);
                self.dispatch(id, [
                    WindowEvent::PointerMoved { position },
                    WindowEvent::PointerScrolled { position, delta_x: 0.0, delta_y },
                ]);
            }
            "type" => {
                let text = a.text.as_deref().ok_or("缺少 text")?;
                for (i, line) in text.split('\n').enumerate() {
                    if i > 0 {
                        self.press(id, Key::Return.into());
                    }
                    if !line.is_empty() {
                        self.press(id, line.into());
                    }
                }
            }
            "key" => {
                let name = a.key.as_deref().ok_or("缺少 key")?;
                if name == "select_all" {
                    // Slint 里 Control 在 macOS 上对应 Cmd
                    let control: SharedString = Key::Control.into();
                    self.dispatch(id, [WindowEvent::KeyPressed { text: control.clone() }]);
                    self.press(id, "a".into());
                    self.dispatch(id, [WindowEvent::KeyReleased { text: control }]);
                } else {
                    self.press(id, key(name).ok_or_else(|| format!("不支持的按键：{name}"))?.into());
                }
            }
            "wait" => pause(Duration::from_secs_f64(a.seconds.unwrap_or(1.0).clamp(0.0, MAX_WAIT_SECS))).await,
            "source" => return Ok(self.source(id)),
            other => return Err(format!("不支持的动作：{other}")),
        }
        pause(STEP).await;
        Ok(None)
    }

    fn press(&self, id: &str, text: SharedString) {
        self.dispatch(id, [WindowEvent::KeyPressed { text: text.clone() }, WindowEvent::KeyReleased { text }]);
    }

    /// 事件处理可能让界面关掉自己，所以先取出窗口的强引用，不在持有借用时派发
    fn dispatch(&self, id: &str, events: impl IntoIterator<Item = WindowEvent>) {
        let Some(instance) = self.instance(id) else { return };
        for event in events {
            instance.window().dispatch_event(event);
        }
    }

    fn edit_data(&self, id: &str, a: &PanelAction) -> Result<Option<String>, String> {
        let state = self.state(id);
        let key = || a.key.as_deref().map(str::trim).filter(|k| !k.is_empty()).ok_or("缺少 key");
        let value = || a.value.clone().ok_or("缺少 value");
        let index = || {
            let (i, len) = (a.index.ok_or("缺少 index")?, state.lists.len(key()?));
            if i < len { Ok(i) } else { Err(format!("列表 {} 只有 {len} 项，没有第 {i} 项（从 0 开始）", key()?)) }
        };
        match a.action.as_str() {
            "data" => {
                let mut text = state.to_json();
                if text.chars().count() > MAX_DATA_CHARS {
                    text = text.chars().take(MAX_DATA_CHARS).collect::<String>() + "……（太长，已截断）";
                }
                return Ok(Some(format!("保存的内容：{text}")));
            }
            "set" => {
                let (k, v) = (key()?, value()?);
                state.values.set(k.into(), v.clone());
                if state.values.get(k) != v {
                    return Err(format!("{k} 没有保存成功：内容太长或键名不允许"));
                }
            }
            "list_add" => state.lists.add(key()?, value()?),
            "list_set" => state.lists.set(key()?, index()?, value()?),
            "list_remove" => state.lists.remove(key()?, index()?),
            other => return Err(format!("不支持的动作：{other}")),
        }
        self.data_changed(id);
        Ok(None)
    }
}

fn key(name: &str) -> Option<Key> {
    Some(match name.to_lowercase().as_str() {
        "return" | "enter" => Key::Return,
        "escape" | "esc" => Key::Escape,
        "backspace" => Key::Backspace,
        "delete" => Key::Delete,
        "tab" => Key::Tab,
        "up" => Key::UpArrow,
        "down" => Key::DownArrow,
        "left" => Key::LeftArrow,
        "right" => Key::RightArrow,
        "space" => Key::Space,
        "home" => Key::Home,
        "end" => Key::End,
        _ => return None,
    })
}
