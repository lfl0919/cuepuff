//! 展示在桌面上的窗口：图片、视频，以及 Agent 自己画的界面。
//!
//! 用户可以直接拖动、缩放、关闭；Agent 用 `window` 工具做同样的事。两边操作的是同一个窗口，
//! 位置大小始终以窗口的实际状态为准，所以用户手动挪过之后 Agent 也知道。

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Image, LogicalPosition, LogicalSize};
use tokio::sync::oneshot;

use super::{App, post};
use crate::MediaViewer;
use crate::computer::{self, ScreenGeometry};
use crate::media::{Frame, Media, WindowRequest};
use crate::platform::{self, VideoState, VideoWindow};

type Reply = oneshot::Sender<Result<String, String>>;

const MIN_EDGE: f64 = 80.0;
const VIDEO_TIMEOUT: Duration = Duration::from_secs(20);

pub struct Item {
    id: String,
    title: String,
    body: Body,
}

enum Body {
    Picture { window: MediaViewer, _animation: Option<slint::Timer> },
    Video { window: VideoWindow, _loading: Option<slint::Timer> },
}

impl Item {
    fn frame(&self) -> ScreenGeometry {
        match &self.body {
            Body::Picture { window, .. } => slint_frame(window.window()),
            Body::Video { window, .. } => window.frame(),
        }
    }

    fn set_frame(&self, g: &ScreenGeometry) {
        match &self.body {
            Body::Picture { window, .. } => {
                set_slint_frame(window.window(), g);
                // 窗口从鼠标下面移走时系统不会通知，悬停时才显示的按钮会一直亮着
                window.window().dispatch_event(slint::platform::WindowEvent::PointerExited);
            }
            Body::Video { window, .. } => window.set_frame(g),
        }
    }
}

fn slint_frame(w: &slint::Window) -> ScreenGeometry {
    let (p, s) = (w.position().to_logical(w.scale_factor()), w.size().to_logical(w.scale_factor()));
    ScreenGeometry { x: p.x.into(), y: p.y.into(), width: s.width.into(), height: s.height.into() }
}

fn set_slint_frame(w: &slint::Window, g: &ScreenGeometry) {
    w.set_size(LogicalSize::new(g.width as f32, g.height as f32));
    w.set_position(LogicalPosition::new(g.x as f32, g.y as f32));
}

fn screen() -> ScreenGeometry {
    computer::primary_screen().unwrap_or(ScreenGeometry { x: 0.0, y: 0.0, width: 1440.0, height: 900.0 })
}

/// 刚打开时的大小：保持比例，不超过屏幕的 45%，小图不放大
fn initial_size(w: f64, h: f64, s: &ScreenGeometry) -> (f64, f64) {
    let (w, h) = if w > 0.0 && h > 0.0 { (w, h) } else { (360.0, 80.0) };
    let k = (s.width * 0.45 / w).min(s.height * 0.6 / h).min(1.0).max(160.0 / w.max(h));
    (w * k, h * k)
}

/// 按中心缩放到指定宽度，保持比例；最大铺满屏幕，并尽量留在屏幕内
fn resize(g: &ScreenGeometry, width: f64, s: &ScreenGeometry) -> ScreenGeometry {
    let ratio = g.height / g.width;
    let max = s.width.min(s.height / ratio);
    let min = if ratio < 1.0 { MIN_EDGE / ratio } else { MIN_EDGE }.min(max);
    let width = width.clamp(min, max);
    let height = width * ratio;
    let out = ScreenGeometry {
        x: g.x + (g.width - width) / 2.0,
        y: g.y + (g.height - height) / 2.0,
        width,
        height,
    };
    keep_inside(out, s)
}

fn keep_inside(mut g: ScreenGeometry, s: &ScreenGeometry) -> ScreenGeometry {
    g.x = g.x.clamp(s.x, (s.x + s.width - g.width).max(s.x));
    g.y = g.y.clamp(s.y, (s.y + s.height - g.height).max(s.y));
    g
}

fn place(g: &ScreenGeometry, position: &str, s: &ScreenGeometry) -> Result<ScreenGeometry, String> {
    const MARGIN: f64 = 24.0;
    /// 顶部多留一些，避开菜单栏
    const TOP: f64 = 44.0;
    let (left, center_x, right) =
        (s.x + MARGIN, s.x + (s.width - g.width) / 2.0, s.x + s.width - g.width - MARGIN);
    let (top, center_y, bottom) =
        (s.y + TOP, s.y + (s.height - g.height) / 2.0, s.y + s.height - g.height - MARGIN);
    let (x, y) = match position {
        "center" => (center_x, center_y),
        "left" => (left, center_y),
        "right" => (right, center_y),
        "top" => (center_x, top),
        "bottom" => (center_x, bottom),
        "top_left" => (left, top),
        "top_right" => (right, top),
        "bottom_left" => (left, bottom),
        "bottom_right" => (right, bottom),
        other => return Err(format!("不支持的 position：{other}")),
    };
    Ok(keep_inside(ScreenGeometry { x, y, ..*g }, s))
}

/// 给模型看的位置大小，如「480×320，在屏幕右上」
fn describe(g: &ScreenGeometry, s: &ScreenGeometry) -> String {
    let third = |center: f64, start: f64, len: f64| (((center - start) / len * 3.0) as i64).clamp(0, 2) as usize;
    let col = third(g.x + g.width / 2.0, s.x, s.width);
    let row = third(g.y + g.height / 2.0, s.y, s.height);
    let place = [["左上", "上方", "右上"], ["左侧", "中间", "右侧"], ["左下", "下方", "右下"]][row][col];
    format!("{:.0}×{:.0}，在屏幕{place}", g.width, g.height)
}

impl App {
    /// 打开图片或视频
    pub(super) fn stage_open(&self, id: Option<String>, title: String, media: Media, muted: bool, reply: Reply) {
        let id = id.map(|i| i.trim().to_string()).filter(|i| !i.is_empty()).unwrap_or_else(|| {
            let used = |n: &usize| self.stage.borrow().iter().any(|i| i.id == format!("media-{n}"));
            format!("media-{}", (1..).find(|n| !used(n)).unwrap_or(1))
        });
        // 同一个 id 换内容：留在用户放好的位置
        let previous = self.stage.borrow().iter().find(|i| i.id == id).map(Item::frame);
        self.stage_close(&id);
        match media {
            Media::Picture(frames) => {
                let _ = reply.send(self.open_picture(id, title, frames, previous));
            }
            Media::Video(source) => self.open_video(id, title, &source, muted, previous, reply),
        }
    }

    fn first_frame(&self, w: f64, h: f64, previous: Option<ScreenGeometry>) -> ScreenGeometry {
        let s = screen();
        let (width, height) = initial_size(w, h, &s);
        let g = ScreenGeometry { x: 0.0, y: 0.0, width, height };
        match previous {
            Some(p) => {
                let (x, y) = (p.x + (p.width - width) / 2.0, p.y + (p.height - height) / 2.0);
                keep_inside(ScreenGeometry { x, y, ..g }, &s)
            }
            None => {
                // 已经有别的窗口时错开一点
                let offset = (self.stage.borrow().len() % 6) as f64 * 32.0;
                let g = place(&g, "center", &s).unwrap_or(g);
                keep_inside(ScreenGeometry { x: g.x + offset, y: g.y + offset, ..g }, &s)
            }
        }
    }

    fn open_picture(
        &self,
        id: String,
        title: String,
        frames: Vec<Frame>,
        previous: Option<ScreenGeometry>,
    ) -> Result<String, String> {
        let first = frames.first().ok_or("图片是空的")?;
        let g = self.first_frame(first.pixels.width().into(), first.pixels.height().into(), previous);
        let window = MediaViewer::new().map_err(|e| format!("创建窗口失败：{e}"))?;
        window.set_picture(Image::from_rgba8(first.pixels.clone()));
        window.set_caption(title.clone().into());
        set_slint_frame(window.window(), &g);
        wire(&window, &id);
        window.show().map_err(|e| format!("显示窗口失败：{e}"))?;
        // 第一次显示时系统可能调整过位置
        let weak = window.as_weak();
        super::when_window_ready(&window, move |_| {
            if let Some(w) = weak.upgrade() {
                set_slint_frame(w.window(), &g);
            }
        });

        let animation = (frames.len() > 1).then(|| animate(&window, frames));
        let text = format!("已展示「{title}」，窗口 id：{id}，{}", describe(&g, &screen()));
        tracing::info!("{text}");
        self.stage.borrow_mut().push(Item { id, title, body: Body::Picture { window, _animation: animation } });
        Ok(text)
    }

    fn open_video(
        &self,
        id: String,
        title: String,
        source: &str,
        muted: bool,
        previous: Option<ScreenGeometry>,
        reply: Reply,
    ) {
        let closed = id.clone();
        let on_close = move || {
            let id = closed.clone();
            post(move |app| app.stage_close(&id));
        };
        let window = match VideoWindow::open(source, &title, muted, on_close) {
            Ok(w) => w,
            Err(e) => {
                let _ = reply.send(Err(e));
                return;
            }
        };
        // 等系统读出画面尺寸再显示，避免先闪一块黑
        let timer = slint::Timer::default();
        let (started, reply, waiting) = (Instant::now(), Cell::new(Some(reply)), id.clone());
        timer.start(slint::TimerMode::Repeated, Duration::from_millis(100), move || {
            let id = waiting.clone();
            let Some(tx) = reply.take() else { return };
            let state = super::APP.with(|a| a.borrow().clone()).and_then(|app| app.video_state(&id));
            match state {
                Some(VideoState::Loading) if started.elapsed() < VIDEO_TIMEOUT => reply.set(Some(tx)),
                Some(VideoState::Ready { width, height }) => {
                    post(move |app| {
                        let _ = tx.send(app.video_ready(&id, width, height, previous));
                    });
                }
                other => {
                    let why = match other {
                        Some(VideoState::Failed(e)) => e,
                        Some(_) => "加载超时".into(),
                        None => "窗口已关闭".into(),
                    };
                    let _ = tx.send(Err(format!("不能播放：{why}")));
                    post(move |app| app.stage_close(&id));
                }
            }
        });
        self.stage.borrow_mut().push(Item { id, title, body: Body::Video { window, _loading: Some(timer) } });
    }

    fn video_state(&self, id: &str) -> Option<VideoState> {
        self.stage.borrow().iter().find(|i| i.id == id).and_then(|i| match &i.body {
            Body::Video { window, .. } => Some(window.state()),
            Body::Picture { .. } => None,
        })
    }

    fn video_ready(&self, id: &str, w: f64, h: f64, previous: Option<ScreenGeometry>) -> Result<String, String> {
        let g = self.first_frame(w, h, previous);
        let mut stage = self.stage.borrow_mut();
        let item = stage.iter_mut().find(|i| i.id == id).ok_or("窗口已关闭")?;
        let Body::Video { window, _loading } = &mut item.body else { return Err("窗口已关闭".into()) };
        *_loading = None;
        if w > 0.0 && h > 0.0 {
            window.set_aspect(w, h);
        }
        window.set_frame(&g);
        window.show();
        let text = format!("正在播放「{}」，窗口 id：{id}，{}", item.title, describe(&g, &screen()));
        tracing::info!("{text}");
        Ok(text)
    }

    pub(super) fn stage_close(&self, id: &str) {
        let mut stage = self.stage.borrow_mut();
        let Some(i) = stage.iter().position(|i| i.id == id) else { return };
        let item = stage.remove(i);
        drop(stage); // 关闭视频窗口会触发回调，先释放借用
        if let Body::Picture { window, .. } = &item.body {
            let _ = window.hide();
        }
        tracing::info!("关闭窗口 {id}");
    }

    /// 屏幕上正在展示的全部窗口（给模型看）。没有时返回空字符串。
    pub(super) fn stage_status(&self) -> String {
        let s = screen();
        let mut lines: Vec<String> = self
            .stage
            .borrow()
            .iter()
            .map(|i| {
                let place = describe(&i.frame(), &s);
                match &i.body {
                    Body::Picture { .. } => format!("{}：图片「{}」，{place}", i.id, i.title),
                    Body::Video { window, .. } => {
                        format!("{}：视频「{}」，{place}，{}", i.id, i.title, window.progress())
                    }
                }
            })
            .collect();
        lines.extend(self.canvas.panels().into_iter().filter_map(|(id, title)| {
            let place = self.canvas.with_window(&id, |w| describe(&slint_frame(w), &s))?;
            Some(format!("{id}：你画的界面「{title}」，{place}"))
        }));
        lines.join("\n")
    }

    /// `window` 工具
    pub(super) fn window_request(&self, req: &WindowRequest) -> Result<String, String> {
        if req.action == "list" {
            let list = self.stage_status();
            return Ok(if list.is_empty() { "屏幕上没有正在展示的窗口".into() } else { list });
        }
        let mut ids: Vec<String> = self.stage.borrow().iter().map(|i| i.id.clone()).collect();
        ids.extend(self.canvas.panels().into_iter().map(|(id, _)| id));
        let close = |id: &str| {
            self.stage_close(id);
            self.canvas.close(id);
        };
        let id = match req.id.as_deref().map(str::trim).filter(|i| !i.is_empty()) {
            Some("all") if req.action == "close" => {
                ids.iter().for_each(|id| close(id));
                return Ok(format!("已关闭 {} 个窗口", ids.len()));
            }
            Some(id) if ids.iter().any(|i| i == id) => id.to_string(),
            None if ids.len() == 1 => ids[0].clone(),
            _ if ids.is_empty() => return Err("屏幕上没有正在展示的窗口，可能已经被用户关掉了".into()),
            _ => return Err(format!("请指定 id，现在有：\n{}", self.stage_status())),
        };
        match req.action.as_str() {
            "close" => {
                close(&id);
                Ok(format!("已关闭 {id}"))
            }
            "set" => self.window_set(&id, req),
            action => {
                let stage = self.stage.borrow();
                let Some(Body::Video { window, .. }) = stage.iter().find(|i| i.id == id).map(|i| &i.body) else {
                    return Err(match action {
                        "play" | "pause" | "mute" | "unmute" | "seek" => format!("{id} 不是视频"),
                        _ => format!("不支持的 action：{action}"),
                    });
                };
                match action {
                    "play" => window.play(),
                    "pause" => window.pause(),
                    "mute" => window.set_muted(true),
                    "unmute" => window.set_muted(false),
                    "seek" => window.seek(req.seconds.ok_or("缺少 seconds")?),
                    _ => return Err(format!("不支持的 action：{action}")),
                }
                Ok(format!("好了，{id} {}", window.progress()))
            }
        }
    }

    fn window_set(&self, id: &str, req: &WindowRequest) -> Result<String, String> {
        let s = screen();
        let stage = self.stage.borrow();
        let item = stage.iter().find(|i| i.id == id);
        let old = match item {
            Some(i) => i.frame(),
            None => self.canvas.with_window(id, slint_frame).ok_or("窗口已关闭")?,
        };
        if req.scale.is_none() && req.width.is_none() && req.position.is_none() && req.dx.is_none() && req.dy.is_none() {
            return Err("要改什么？可用 scale、width、position、dx、dy".into());
        }
        let mut g = old;
        if let Some(width) = req.width.or(req.scale.map(|k| old.width * k)) {
            if !(width.is_finite() && width > 0.0) {
                return Err("大小必须大于 0".into());
            }
            g = resize(&g, width, &s);
        }
        if let Some(p) = &req.position {
            g = place(&g, p, &s)?;
        }
        g.x += req.dx.unwrap_or(0.0);
        g.y += req.dy.unwrap_or(0.0);
        g = keep_inside(g, &s);
        match item {
            Some(i) => i.set_frame(&g),
            None => {
                self.canvas.with_window(id, |w| set_slint_frame(w, &g));
            }
        }
        Ok(format!("{id}：{} → {}", describe(&old, &s), describe(&g, &s)))
    }
}

/// 动图：按每帧的时间轮流换画面
fn animate(window: &MediaViewer, frames: Vec<Frame>) -> slint::Timer {
    let frames: Rc<Vec<(Image, Duration)>> =
        Rc::new(frames.into_iter().map(|f| (Image::from_rgba8(f.pixels), f.delay)).collect());
    let timer = slint::Timer::default();
    let (weak, started) = (window.as_weak(), Instant::now());
    let total: Duration = frames.iter().map(|f| f.1).sum();
    let shown = Cell::new(0);
    let tick = frames.iter().map(|f| f.1).min().unwrap_or(total);
    timer.start(slint::TimerMode::Repeated, tick, move || {
        let mut t = Duration::from_nanos((started.elapsed().as_nanos() % total.as_nanos()) as u64);
        let index = frames.iter().position(|(_, d)| {
            let hit = t < *d;
            t = t.saturating_sub(*d);
            hit
        });
        if let (Some(i), Some(w)) = (index, weak.upgrade())
            && shown.replace(i) != i
        {
            w.set_picture(frames[i].0.clone());
        }
    });
    timer
}

/// 接上用户在图片窗口里的操作
fn wire(window: &MediaViewer, id: &str) {
    // 按下时的鼠标位置和窗口位置，拖动按屏幕坐标计算，窗口跟着动也不会抖
    type Grab = ((f64, f64), ScreenGeometry);
    let start: Rc<Cell<Option<Grab>>> = Rc::default();
    let weak = window.as_weak();
    let s = start.clone();
    window.on_grabbed(move || {
        let Some(w) = weak.upgrade() else { return };
        match platform::mouse_position() {
            Some(m) => s.set(Some((m, slint_frame(w.window())))),
            None => {
                use slint::winit_030::WinitWindowAccessor;
                w.window().with_winit_window(|win| win.drag_window().ok());
            }
        }
    });
    let moved = move || {
        let ((x0, y0), g) = start.get()?;
        let (x, y) = platform::mouse_position()?;
        Some((x - x0, y - y0, g))
    };
    let (weak, m) = (window.as_weak(), moved.clone());
    window.on_dragged(move || {
        if let (Some(w), Some((dx, dy, g))) = (weak.upgrade(), m()) {
            w.window().set_position(LogicalPosition::new((g.x + dx) as f32, (g.y + dy) as f32));
        }
    });
    let weak = window.as_weak();
    window.on_resized(move || {
        if let (Some(w), Some((dx, _, g))) = (weak.upgrade(), moved()) {
            // 左上角不动
            let size = resize(&g, g.width + dx, &screen());
            set_slint_frame(w.window(), &ScreenGeometry { x: g.x, y: g.y, ..size });
        }
    });
    let weak = window.as_weak();
    window.on_zoom(move |k| {
        if let Some(w) = weak.upgrade() {
            let g = slint_frame(w.window());
            set_slint_frame(w.window(), &resize(&g, g.width * f64::from(k), &screen()));
        }
    });
    // 双击：放大到接近全屏，再双击回到原来的位置和大小
    let (weak, before) = (window.as_weak(), Cell::new(None::<ScreenGeometry>));
    window.on_toggle_size(move || {
        let Some(w) = weak.upgrade() else { return };
        let s = screen();
        let g = slint_frame(w.window());
        let target = before.take().unwrap_or_else(|| {
            before.set(Some(g));
            let big = resize(&g, (s.width * 0.88).min(s.height * 0.88 * g.width / g.height), &s);
            place(&big, "center", &s).unwrap_or(big)
        });
        set_slint_frame(w.window(), &target);
    });
    let id = id.to_string();
    window.on_dismissed(move || {
        let id = id.clone();
        post(move |app| app.stage_close(&id));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: ScreenGeometry = ScreenGeometry { x: 0.0, y: 0.0, width: 1500.0, height: 900.0 };

    fn geo(x: f64, y: f64, width: f64, height: f64) -> ScreenGeometry {
        ScreenGeometry { x, y, width, height }
    }

    #[test]
    fn sizes_keep_ratio_and_stay_on_screen() {
        // 大图缩到屏幕以内，小图不放大（但至少看得清）
        let (w, h) = initial_size(4000.0, 2000.0, &S);
        assert!(w <= 675.1 && (w / h - 2.0).abs() < 1e-6);
        assert_eq!(initial_size(300.0, 200.0, &S), (300.0, 200.0));
        assert_eq!(initial_size(16.0, 16.0, &S), (160.0, 160.0));
        // 缩小一半：中心不动
        let g = resize(&geo(400.0, 300.0, 600.0, 300.0), 300.0, &S);
        assert_eq!((g.x, g.y, g.width, g.height), (550.0, 375.0, 300.0, 150.0));
        // 放得再大也不超出屏幕，缩得再小也还点得到
        let big = resize(&geo(1200.0, 700.0, 300.0, 150.0), 99999.0, &S);
        assert_eq!((big.x, big.width), (0.0, 1500.0));
        assert!(resize(&g, 1.0, &S).height >= MIN_EDGE - 1e-6);
    }

    #[test]
    fn places_match_their_description() {
        let g = geo(600.0, 400.0, 300.0, 200.0);
        for (name, text) in [
            ("center", "中间"), ("top_right", "右上"), ("bottom_left", "左下"), ("left", "左侧"), ("top", "上方"),
        ] {
            let p = place(&g, name, &S).unwrap();
            assert!(describe(&p, &S).ends_with(text), "{name}: {}", describe(&p, &S));
            assert!(p.x >= 0.0 && p.y >= 0.0 && p.x + p.width <= S.width && p.y + p.height <= S.height);
        }
        assert!(place(&g, "月球", &S).is_err());
    }
}
