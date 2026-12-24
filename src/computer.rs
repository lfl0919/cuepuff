//! 截图、坐标换算与键鼠执行（需求 §3）。v1 只操作主显示器。
//!
//! 坐标链路：模型坐标（像素或 0–1000）→ 截图像素 → 屏幕逻辑坐标（enigo 使用）。

use std::io::Cursor;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use image::{DynamicImage, imageops::FilterType};
use xcap::Monitor;

use crate::a11y;
use crate::config::CoordMode;
use crate::llm::{ComputerAction, ScrollDirection, ToolOutput};

#[derive(Debug, Clone)]
pub struct Screenshot {
    pub jpeg_base64: String,
    pub width: u32,
    pub height: u32,
    /// 随截图一起给模型的文字（如编号元素清单）
    pub caption: Option<String>,
}

/// 主显示器几何信息（逻辑坐标）
#[derive(Debug, Clone, Copy)]
pub struct ScreenGeometry {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

fn primary_monitor() -> Result<Monitor> {
    Monitor::all()?
        .into_iter()
        .find(|m| m.is_primary().unwrap_or(false))
        .ok_or_else(|| anyhow!("找不到主显示器"))
}

pub fn primary_screen() -> Result<ScreenGeometry> {
    let m = primary_monitor()?;
    // macOS 上 xcap 返回的是逻辑尺寸；其他平台是物理像素，需要除以缩放比例。
    let scale = if cfg!(target_os = "macos") { 1.0 } else { m.scale_factor()? as f64 };
    Ok(ScreenGeometry {
        x: m.x()? as f64 / scale,
        y: m.y()? as f64 / scale,
        width: m.width()? as f64 / scale,
        height: m.height()? as f64 / scale,
    })
}

pub struct Computer {
    max_edge: u32,
    coord_mode: CoordMode,
    /// 最近一次发给模型的截图尺寸，像素坐标以它为准
    last_shot: Option<(u32, u32)>,
    /// 上次截图之后的点击位置（占屏幕的比例），下一张截图上标出来，让模型看到自己点在了哪里
    pending_clicks: Vec<(f64, f64)>,
}

impl Computer {
    pub fn new(max_edge: u32, coord_mode: CoordMode) -> Self {
        Self { max_edge, coord_mode, last_shot: None, pending_clicks: Vec::new() }
    }

    /// 执行一个动作（阻塞，需在 spawn_blocking 中调用）
    pub fn execute(&mut self, action: &ComputerAction) -> Result<ToolOutput> {
        let screen = primary_screen()?;
        // 记下点击位置，下一张截图上标出
        match action {
            ComputerAction::LeftClick { x, y }
            | ComputerAction::RightClick { x, y }
            | ComputerAction::MiddleClick { x, y }
            | ComputerAction::DoubleClick { x, y } => {
                let f = self.to_fraction(screen, *x, *y);
                self.pending_clicks.push(f);
            }
            ComputerAction::LeftClickDrag { to, .. } => {
                let f = self.to_fraction(screen, to.0, to.1);
                self.pending_clicks.push(f);
            }
            _ => {}
        }
        let to_screen = |x: f64, y: f64| self.to_screen(screen, x, y);
        match action {
            ComputerAction::Screenshot { marks, app: Some(app) } => {
                // 指定应用：截它自己的窗口（可在后台、被遮挡），不影响点击坐标的换算
                return Ok(ToolOutput::Image(self.window_screenshot(app, *marks)?));
            }
            ComputerAction::Screenshot { marks, app: None } => {
                let shot = self.screenshot(*marks)?;
                self.last_shot = Some((shot.width, shot.height));
                self.pending_clicks.clear();
                return Ok(ToolOutput::Image(shot));
            }
            ComputerAction::MouseMove { x, y } => {
                let (x, y) = to_screen(*x, *y);
                enigo()?.move_mouse(x, y, Coordinate::Abs)?;
            }
            ComputerAction::LeftClick { x, y } => click(to_screen(*x, *y), Button::Left, 1)?,
            ComputerAction::RightClick { x, y } => click(to_screen(*x, *y), Button::Right, 1)?,
            ComputerAction::MiddleClick { x, y } => click(to_screen(*x, *y), Button::Middle, 1)?,
            ComputerAction::DoubleClick { x, y } => click(to_screen(*x, *y), Button::Left, 2)?,
            ComputerAction::LeftClickDrag { from, to } => {
                let (fx, fy) = to_screen(from.0, from.1);
                let (tx, ty) = to_screen(to.0, to.1);
                let mut e = enigo()?;
                e.move_mouse(fx, fy, Coordinate::Abs)?;
                e.button(Button::Left, Direction::Press)?;
                std::thread::sleep(Duration::from_millis(80));
                e.move_mouse(tx, ty, Coordinate::Abs)?;
                std::thread::sleep(Duration::from_millis(80));
                e.button(Button::Left, Direction::Release)?;
            }
            ComputerAction::Type { text } => type_text(text)?,
            ComputerAction::Key { keys } => {
                let keys = keys.clone();
                on_main_thread(move || press_combo(&keys))?
            }
            ComputerAction::Scroll { x, y, direction, amount } => {
                let (sx, sy) = to_screen(*x, *y);
                let mut e = enigo()?;
                e.move_mouse(sx, sy, Coordinate::Abs)?;
                let n = *amount as i32;
                match direction {
                    ScrollDirection::Down => e.scroll(n, Axis::Vertical)?,
                    ScrollDirection::Up => e.scroll(-n, Axis::Vertical)?,
                    ScrollDirection::Right => e.scroll(n, Axis::Horizontal)?,
                    ScrollDirection::Left => e.scroll(-n, Axis::Horizontal)?,
                }
            }
            ComputerAction::Wait { seconds } => {
                std::thread::sleep(Duration::from_secs_f64(seconds.clamp(0.0, 10.0)));
            }
        }
        Ok(ToolOutput::Text("OK".into()))
    }

    /// 截取主显示器并缩放到 `max_edge`，编码为 JPEG。
    /// `marks` 时读取前台应用和 Dock 的界面元素，在图上画编号框并附元素清单。
    pub fn screenshot(&self, marks: bool) -> Result<Screenshot> {
        let m = primary_monitor()?;
        let img = m.capture_image().context("截图失败（macOS 需要授予屏幕录制权限）")?;
        let (w, h) = scaled_size(img.width(), img.height(), self.max_edge);
        let mut resized = image::imageops::resize(&img, w, h, FilterType::Triangle);
        let mut caption = None;
        if marks {
            match a11y::snapshot(None, None) {
                Ok(snap) => {
                    let screen = primary_screen()?;
                    let area = a11y::Rect { x: screen.x, y: screen.y, w: screen.width, h: screen.height };
                    draw_element_marks(&mut resized, &snap.elements, area);
                    caption = Some(snap.describe());
                }
                Err(e) => caption = Some(format!("（读取界面元素失败：{e:#}，请按坐标操作）")),
            }
        }
        for (i, (fx, fy)) in self.pending_clicks.iter().enumerate() {
            draw_click_marker(&mut resized, fx * w as f64, fy * h as f64, i + 1);
        }
        let (jpeg_base64, width, height) = encode_jpeg(resized)?;
        Ok(Screenshot { jpeg_base64, width, height, caption })
    }

    /// 截取某个应用的窗口（即使在后台、被其他窗口遮挡）。坐标不能用来点击，只能按编号操作。
    fn window_screenshot(&self, app: &str, marks: bool) -> Result<Screenshot> {
        let wanted = app.to_lowercase();
        let windows = xcap::Window::all()?;
        let window = windows
            .iter()
            .filter(|w| !w.is_minimized().unwrap_or(false))
            .filter(|w| {
                let name = w.app_name().unwrap_or_default().to_lowercase();
                !name.is_empty() && (name == wanted || name.contains(&wanted) || wanted.contains(&name))
            })
            .max_by_key(|w| w.width().unwrap_or(0) * w.height().unwrap_or(0))
            .ok_or_else(|| anyhow!("没有找到「{app}」的可见窗口（可能已最小化或没有打开窗口）"))?;
        let img = window.capture_image().context("截取窗口失败")?;
        let (w, h) = scaled_size(img.width(), img.height(), self.max_edge);
        let mut resized = image::imageops::resize(&img, w, h, FilterType::Triangle);
        let mut caption = format!(
            "这是「{app}」窗口的单独截图，不是整个屏幕，图上的坐标不能用于点击。操作请用 ui_act 按编号进行，或先 app_focus 切到前台。"
        );
        if marks {
            match a11y::snapshot(Some(app), None) {
                Ok(snap) => {
                    // 窗口在屏幕上的逻辑坐标（macOS 上 xcap 返回逻辑坐标）
                    let scale = if cfg!(target_os = "macos") { 1.0 } else { window.current_monitor()?.scale_factor()? as f64 };
                    let area = a11y::Rect {
                        x: window.x()? as f64 / scale,
                        y: window.y()? as f64 / scale,
                        w: window.width()? as f64 / scale,
                        h: window.height()? as f64 / scale,
                    };
                    draw_element_marks(&mut resized, &snap.elements, area);
                    caption = format!("{caption}\n{}", snap.describe());
                }
                Err(e) => caption = format!("{caption}\n（读取界面元素失败：{e:#}）"),
            }
        }
        let (jpeg_base64, width, height) = encode_jpeg(resized)?;
        Ok(Screenshot { jpeg_base64, width, height, caption: Some(caption) })
    }

    /// 在屏幕逻辑坐标 (x, y) 处点击（按元素中心点击用）
    pub fn click_screen(&mut self, x: f64, y: f64) -> Result<()> {
        if let Ok(screen) = primary_screen() {
            self.pending_clicks.push(((x - screen.x) / screen.width, (y - screen.y) / screen.height));
        }
        click((x.round() as i32, y.round() as i32), Button::Left, 1)
    }

    /// 模型坐标 → 屏幕逻辑坐标
    fn to_screen(&self, screen: ScreenGeometry, x: f64, y: f64) -> (i32, i32) {
        let (fx, fy) = self.to_fraction(screen, x, y);
        // TODO(P3)：Windows 上 enigo 使用物理像素还是逻辑坐标，需在实机确认。
        ((screen.x + fx * screen.width).round() as i32, (screen.y + fy * screen.height).round() as i32)
    }

    /// 模型坐标 → 占屏幕宽高的比例（0–1）
    fn to_fraction(&self, screen: ScreenGeometry, x: f64, y: f64) -> (f64, f64) {
        let (fx, fy) = match self.coord_mode {
            CoordMode::Norm1000 => (x / 1000.0, y / 1000.0),
            CoordMode::Pixel => {
                let (w, h) = self.last_shot.unwrap_or_else(|| {
                    // 还没截过图时，按截图会得到的尺寸换算
                    let (pw, ph) = (screen.width.round() as u32, screen.height.round() as u32);
                    scaled_size(pw, ph, self.max_edge)
                });
                (x / w as f64, y / h as f64)
            }
        };
        (fx.clamp(0.0, 1.0), fy.clamp(0.0, 1.0))
    }
}

/// Agent 自己画的界面的画面：缩到合适大小，标出刚才点击的位置
pub fn panel_screenshot(img: image::RgbaImage, clicks: &[(f64, f64)]) -> Result<Screenshot> {
    const MAX_EDGE: u32 = 900;
    let mut img = if img.width().max(img.height()) > MAX_EDGE {
        DynamicImage::ImageRgba8(img).resize(MAX_EDGE, MAX_EDGE, image::imageops::FilterType::Triangle).into_rgba8()
    } else {
        img
    };
    let (w, h) = (f64::from(img.width()), f64::from(img.height()));
    for (i, (x, y)) in clicks.iter().enumerate() {
        draw_click_marker(&mut img, x * w, y * h, i);
    }
    let (jpeg_base64, width, height) = encode_jpeg(img)?;
    Ok(Screenshot { jpeg_base64, width, height, caption: None })
}

fn encode_jpeg(img: image::RgbaImage) -> Result<(String, u32, u32)> {
    let (w, h) = (img.width(), img.height());
    let rgb = DynamicImage::ImageRgba8(img).to_rgb8();
    let mut buf = Cursor::new(Vec::new());
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 80).encode_image(&rgb)?;
    Ok((B64.encode(buf.into_inner()), w, h))
}

/// 把元素边框（屏幕逻辑坐标）映射到图片上，画彩色框和编号。`area` 是这张图对应的屏幕区域。
fn draw_element_marks(img: &mut image::RgbaImage, elements: &[a11y::Element], area: a11y::Rect) {
    const COLORS: [[u8; 3]; 6] = [[230, 25, 75], [0, 130, 200], [60, 160, 60], [245, 130, 48], [145, 30, 180], [0, 128, 128]];
    let (iw, ih) = (img.width() as f64, img.height() as f64);
    for e in elements {
        let Some(f) = e.frame else { continue };
        // 只画在这张图范围内的元素
        if f.x + f.w <= area.x || f.y + f.h <= area.y || f.x >= area.x + area.w || f.y >= area.y + area.h {
            continue;
        }
        let x0 = ((f.x - area.x) / area.w * iw).max(0.0);
        let y0 = ((f.y - area.y) / area.h * ih).max(0.0);
        let x1 = ((f.x + f.w - area.x) / area.w * iw).min(iw - 1.0);
        let y1 = ((f.y + f.h - area.y) / area.h * ih).min(ih - 1.0);
        let c = COLORS[e.id as usize % COLORS.len()];
        let color = image::Rgba([c[0], c[1], c[2], 255]);
        draw_rect(img, x0 as i64, y0 as i64, x1 as i64, y1 as i64, color);
        draw_label(img, x0 as i64, y0 as i64, e.id, color);
    }
}

fn draw_rect(img: &mut image::RgbaImage, x0: i64, y0: i64, x1: i64, y1: i64, color: image::Rgba<u8>) {
    let (w, h) = (img.width() as i64, img.height() as i64);
    let mut put = |x: i64, y: i64| {
        if x >= 0 && y >= 0 && x < w && y < h {
            img.put_pixel(x as u32, y as u32, color);
        }
    };
    for t in 0..2 {
        for x in x0..=x1 {
            put(x, y0 + t);
            put(x, y1 - t);
        }
        for y in y0..=y1 {
            put(x0 + t, y);
            put(x1 - t, y);
        }
    }
}

/// 3×5 点阵数字，每个数字 5 行、每行 3 位
const DIGITS: [[u8; 5]; 10] = [
    [0b111, 0b101, 0b101, 0b101, 0b111],
    [0b010, 0b110, 0b010, 0b010, 0b111],
    [0b111, 0b001, 0b111, 0b100, 0b111],
    [0b111, 0b001, 0b111, 0b001, 0b111],
    [0b101, 0b101, 0b111, 0b001, 0b001],
    [0b111, 0b100, 0b111, 0b001, 0b111],
    [0b111, 0b100, 0b111, 0b101, 0b111],
    [0b111, 0b001, 0b010, 0b010, 0b010],
    [0b111, 0b101, 0b111, 0b101, 0b111],
    [0b111, 0b101, 0b111, 0b001, 0b111],
];

/// 在 (x, y) 处画一个彩色底、白色数字的编号标签（放大 2 倍）
fn draw_label(img: &mut image::RgbaImage, x: i64, y: i64, number: u32, color: image::Rgba<u8>) {
    const SCALE: i64 = 2;
    let text = number.to_string();
    let (w, h) = (img.width() as i64, img.height() as i64);
    let label_w = text.len() as i64 * 4 * SCALE + SCALE;
    let label_h = 5 * SCALE + 2 * SCALE;
    // 标签放在框的左上角外侧；放不下时放进框内
    let ly = if y - label_h >= 0 { y - label_h } else { y };
    let lx = x.min(w - label_w).max(0);
    let mut put = |px: i64, py: i64, c: image::Rgba<u8>| {
        if px >= 0 && py >= 0 && px < w && py < h {
            img.put_pixel(px as u32, py as u32, c);
        }
    };
    for py in ly..ly + label_h {
        for px in lx..lx + label_w {
            put(px, py, color);
        }
    }
    let white = image::Rgba([255, 255, 255, 255]);
    for (i, ch) in text.bytes().enumerate() {
        let glyph = DIGITS[(ch - b'0') as usize];
        let gx = lx + SCALE + i as i64 * 4 * SCALE;
        for (row, bits) in glyph.iter().enumerate() {
            for col in 0..3 {
                if bits & (0b100 >> col) != 0 {
                    for dy in 0..SCALE {
                        for dx in 0..SCALE {
                            put(gx + col * SCALE + dx, ly + SCALE + row as i64 * SCALE + dy, white);
                        }
                    }
                }
            }
        }
    }
}

/// 在截图上画点击标记：红色圆圈 + 十字，外面描白边以便在任何背景上都看得清；
/// 右上角用 1–9 个小方块表示第几次点击。
fn draw_click_marker(img: &mut image::RgbaImage, cx: f64, cy: f64, index: usize) {
    const RED: image::Rgba<u8> = image::Rgba([255, 30, 30, 255]);
    const WHITE: image::Rgba<u8> = image::Rgba([255, 255, 255, 255]);
    let (w, h) = (img.width() as i64, img.height() as i64);
    let mut put = |x: i64, y: i64, c: image::Rgba<u8>| {
        if x >= 0 && y >= 0 && x < w && y < h {
            img.put_pixel(x as u32, y as u32, c);
        }
    };
    let (cx, cy) = (cx.round() as i64, cy.round() as i64);
    // 先画白色描边，再画红色
    for (color, grow) in [(WHITE, 1i64), (RED, 0i64)] {
        // 圆环：半径 9~11
        for dy in -13i64..=13 {
            for dx in -13i64..=13 {
                let d = ((dx * dx + dy * dy) as f64).sqrt();
                if d >= 9.0 - grow as f64 && d <= 11.0 + grow as f64 {
                    put(cx + dx, cy + dy, color);
                }
            }
        }
        // 十字：长 16，宽 2
        for t in -16i64..=16 {
            for k in (-1 - grow)..=(grow) {
                put(cx + t, cy + k, color);
                put(cx + k, cy + t, color);
            }
        }
    }
    // 编号：右上角一排小方块
    for n in 0..index.min(9) as i64 {
        let (bx, by) = (cx + 14 + n * 5, cy - 18);
        for dy in -1..=4 {
            for dx in -1..=4 {
                let edge = dx == -1 || dy == -1 || dx == 4 || dy == 4;
                put(bx + dx, by + dy, if edge { WHITE } else { RED });
            }
        }
    }
}

fn scaled_size(w: u32, h: u32, max_edge: u32) -> (u32, u32) {
    let long = w.max(h);
    if long <= max_edge {
        return (w, h);
    }
    let r = max_edge as f64 / long as f64;
    (((w as f64) * r).round() as u32, ((h as f64) * r).round() as u32)
}

fn enigo() -> Result<Enigo> {
    Enigo::new(&Settings::default()).map_err(|e| anyhow!("无法初始化键鼠控制（macOS 需要授予辅助功能权限）: {e}"))
}

fn click((x, y): (i32, i32), button: Button, times: u32) -> Result<()> {
    let mut e = enigo()?;
    e.move_mouse(x, y, Coordinate::Abs)?;
    std::thread::sleep(Duration::from_millis(30));
    for _ in 0..times {
        e.button(button, Direction::Click)?;
    }
    Ok(())
}

/// 输入文本。非 ASCII（如中文）走剪贴板粘贴，避免输入法干扰。
fn type_text(text: &str) -> Result<()> {
    if text.is_ascii() {
        let text = text.to_string();
        return on_main_thread(move || Ok(enigo()?.text(&text)?));
    }
    let mut clipboard = arboard::Clipboard::new().context("无法访问剪贴板")?;
    let previous = clipboard.get_text().ok();
    clipboard.set_text(text.to_string())?;
    std::thread::sleep(Duration::from_millis(50));
    on_main_thread(|| press_combo(if cfg!(target_os = "macos") { "cmd+v" } else { "ctrl+v" }))?;
    std::thread::sleep(Duration::from_millis(150));
    if let Some(prev) = previous {
        let _ = clipboard.set_text(prev);
    }
    Ok(())
}

static MAIN_THREAD: std::sync::OnceLock<std::thread::ThreadId> = std::sync::OnceLock::new();

/// 在 main 函数开头调用，记录主线程
pub fn init_main_thread() {
    let _ = MAIN_THREAD.set(std::thread::current().id());
}

/// 在主线程上执行并等待结果。
///
/// macOS 上查询键盘布局的系统接口（TSM / TIS）只允许在主线程调用。enigo 按带字母的键时
/// 会用到它，在后台线程调用会被系统直接终止进程（SIGTRAP）。所以键盘输入都放到主线程执行。
fn on_main_thread<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    if MAIN_THREAD.get() == Some(&std::thread::current().id()) {
        return f();
    }
    let (tx, rx) = std::sync::mpsc::channel();
    slint::invoke_from_event_loop(move || {
        let _ = tx.send(f());
    })
    .map_err(|e| anyhow!("事件循环不可用：{e}"))?;
    rx.recv().map_err(|_| anyhow!("主线程没有返回结果"))?
}

/// 按下组合键，如 `cmd+shift+a`、`Return`、`ctrl+c`
/// 按下组合键（必须在主线程调用，见 `on_main_thread`）
fn press_combo(combo: &str) -> Result<()> {
    let keys: Vec<Key> = combo
        .split('+')
        .map(|t| parse_key(t.trim()))
        .collect::<Result<_>>()?;
    let Some((main, modifiers)) = keys.split_last() else {
        bail!("空的按键: {combo}");
    };
    let mut e = enigo()?;
    for m in modifiers {
        e.key(*m, Direction::Press)?;
    }
    e.key(*main, Direction::Click)?;
    for m in modifiers.iter().rev() {
        e.key(*m, Direction::Release)?;
    }
    Ok(())
}

fn parse_key(token: &str) -> Result<Key> {
    let lower = token.to_lowercase();
    Ok(match lower.as_str() {
        "cmd" | "command" | "meta" | "super" | "win" | "windows" => Key::Meta,
        "ctrl" | "control" => Key::Control,
        "alt" | "option" | "opt" => Key::Alt,
        "shift" => Key::Shift,
        "enter" | "return" => Key::Return,
        "esc" | "escape" => Key::Escape,
        "tab" => Key::Tab,
        "space" => Key::Space,
        "backspace" => Key::Backspace,
        "delete" | "del" => Key::Delete,
        "up" | "arrowup" => Key::UpArrow,
        "down" | "arrowdown" => Key::DownArrow,
        "left" | "arrowleft" => Key::LeftArrow,
        "right" | "arrowright" => Key::RightArrow,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" | "page_up" => Key::PageUp,
        "pagedown" | "page_down" => Key::PageDown,
        "f1" => Key::F1,
        "f2" => Key::F2,
        "f3" => Key::F3,
        "f4" => Key::F4,
        "f5" => Key::F5,
        "f6" => Key::F6,
        "f7" => Key::F7,
        "f8" => Key::F8,
        "f9" => Key::F9,
        "f10" => Key::F10,
        "f11" => Key::F11,
        "f12" => Key::F12,
        _ => {
            let mut chars = lower.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) => Key::Unicode(c),
                _ => bail!("无法识别的按键: {token}"),
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_is_drawn_at_click_point() {
        let mut img = image::RgbaImage::from_pixel(200, 100, image::Rgba([0, 0, 0, 255]));
        draw_click_marker(&mut img, 100.0, 50.0, 2);
        // 十字中心是红色，圆环上是红色，远处保持原样
        assert_eq!(img.get_pixel(100, 50).0, [255, 30, 30, 255]);
        assert_eq!(img.get_pixel(110, 50).0, [255, 30, 30, 255]);
        assert_eq!(img.get_pixel(10, 10).0, [0, 0, 0, 255]);
        // 靠近边缘也不会越界
        draw_click_marker(&mut img, 0.0, 0.0, 9);
    }

    /// 元素框按区域正确映射到图片上，编号标签画在框的左上角
    #[test]
    fn element_marks_map_to_image() {
        let mut img = image::RgbaImage::from_pixel(200, 100, image::Rgba([0, 0, 0, 255]));
        let area = a11y::Rect { x: 100.0, y: 50.0, w: 400.0, h: 200.0 }; // 图片对应屏幕上的这块区域（2 倍缩小）
        let e = |id, frame| a11y::Element {
            id,
            role: String::new(),
            kind: "按钮".into(),
            name: String::new(),
            value: None,
            frame,
            enabled: true,
            area: a11y::Area::Dock,
        };
        let elements = [
            e(7, Some(a11y::Rect { x: 200.0, y: 150.0, w: 100.0, h: 40.0 })), // → 图上 (50,50)-(100,70)
            e(8, Some(a11y::Rect { x: 900.0, y: 900.0, w: 10.0, h: 10.0 })),  // 区域外，不画
            e(9, None),                                                         // 没有位置，不画
        ];
        draw_element_marks(&mut img, &elements, area);
        let black = [0, 0, 0, 255];
        assert_ne!(img.get_pixel(50, 60).0, black, "左边框");
        assert_ne!(img.get_pixel(100, 60).0, black, "右边框");
        assert_eq!(img.get_pixel(75, 60).0, black, "框内部不填充");
        assert_ne!(img.get_pixel(52, 46).0, black, "框上方有编号标签");
        assert_eq!(img.get_pixel(190, 95).0, black, "区域外的元素不画");
    }

    #[test]
    fn labels_handle_multi_digit_and_edges() {
        let mut img = image::RgbaImage::from_pixel(60, 30, image::Rgba([0, 0, 0, 255]));
        draw_label(&mut img, 0, 0, 123, image::Rgba([255, 0, 0, 255]));
        draw_label(&mut img, 58, 28, 7, image::Rgba([255, 0, 0, 255])); // 贴边也不越界
        assert!(img.pixels().any(|p| p.0 == [255, 255, 255, 255]), "数字是白色的");
    }

    /// 使用手册里写到的每个组合键都必须能被按出来
    #[test]
    fn manual_shortcuts_are_parseable() {
        const MODIFIERS: [&str; 6] = ["cmd", "ctrl", "alt", "shift", "win", "option"];
        let mut checked = 0;
        for manual in [include_str!("agent/manual_macos.md"), include_str!("agent/manual_windows.md")] {
            for token in manual.split(|c: char| c.is_whitespace() || "，、（）。；：→\"".contains(c)) {
                let first = token.split('+').next().unwrap_or_default();
                if !token.contains('+') || !MODIFIERS.contains(&first) {
                    continue;
                }
                for part in token.split('+') {
                    if let Err(e) = parse_key(part) {
                        panic!("手册里的快捷键 {token} 无法解析：{e}");
                    }
                }
                checked += 1;
            }
        }
        assert!(checked > 40, "只检查到 {checked} 个快捷键，解析逻辑可能有误");
    }

    #[test]
    fn fraction_matches_coordinate_mode() {
        let screen = ScreenGeometry { x: 0.0, y: 0.0, width: 1512.0, height: 982.0 };
        let mut c = Computer::new(1280, CoordMode::Pixel);
        c.last_shot = Some((1280, 831));
        let (fx, fy) = c.to_fraction(screen, 640.0, 831.0);
        assert!((fx - 0.5).abs() < 1e-9 && (fy - 1.0).abs() < 1e-9);
        assert_eq!(c.to_screen(screen, 640.0, 415.5), (756, 491));

        let c = Computer::new(1280, CoordMode::Norm1000);
        let (fx, fy) = c.to_fraction(screen, 250.0, 1000.0);
        assert!((fx - 0.25).abs() < 1e-9 && (fy - 1.0).abs() < 1e-9);
    }
}
