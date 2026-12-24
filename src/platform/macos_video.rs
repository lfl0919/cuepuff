//! 视频窗口：系统的 AVPlayerView，自带播放、进度、音量、全屏控制条。所有方法都必须在主线程调用。

use std::ptr::NonNull;

use objc2::rc::Retained;
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSBackingStoreType, NSFloatingWindowLevel, NSScreen, NSWindow, NSWindowStyleMask, NSWindowWillCloseNotification,
};
use objc2_av_foundation::{AVPlayer, AVPlayerItemStatus};
use objc2_av_kit::{AVPlayerView, AVPlayerViewControlsStyle};
use objc2_core_media::CMTime;
use objc2_foundation::{NSNotification, NSNotificationCenter, NSPoint, NSRect, NSSize, NSString, NSURL};

use super::VideoState;
use crate::computer::ScreenGeometry;

pub struct VideoWindow {
    window: Retained<NSWindow>,
    player: Retained<AVPlayer>,
    observer: Retained<ProtocolObject<dyn NSObjectProtocol>>,
}

impl VideoWindow {
    /// 创建窗口并开始加载，还不显示；`state` 变成 Ready 后再 `show`。
    pub fn open(source: &str, title: &str, muted: bool, on_close: impl Fn() + 'static) -> Result<Self, String> {
        let mtm = MainThreadMarker::new().ok_or("必须在主线程创建视频窗口")?;
        let url = if source.starts_with('/') {
            NSURL::fileURLWithPath(&NSString::from_str(source))
        } else {
            NSURL::URLWithString(&NSString::from_str(source)).ok_or("视频地址格式不对")?
        };
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Resizable
            | NSWindowStyleMask::FullSizeContentView;
        let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(640.0, 360.0));
        // SAFETY: 都在主线程调用；关闭时不自动释放，由 Retained 管理生命周期
        unsafe {
            let window = NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                rect,
                style,
                NSBackingStoreType::Buffered,
                false,
            );
            window.setReleasedWhenClosed(false);
            window.setTitle(&NSString::from_str(title));
            window.setTitlebarAppearsTransparent(true);
            window.setMovableByWindowBackground(true);
            window.setLevel(NSFloatingWindowLevel);
            window.setContentMinSize(NSSize::new(200.0, 80.0));

            let player = AVPlayer::playerWithURL(&url, mtm);
            player.setMuted(muted);
            let view = AVPlayerView::initWithFrame(AVPlayerView::alloc(mtm), rect);
            view.setPlayer(Some(&player));
            view.setControlsStyle(AVPlayerViewControlsStyle::Floating);
            view.setShowsFullScreenToggleButton(true);
            window.setContentView(Some(&view));

            let on_close = block2::RcBlock::new(move |_: NonNull<NSNotification>| on_close());
            let observer = NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
                Some(NSWindowWillCloseNotification),
                Some(&window),
                None,
                &on_close,
            );
            Ok(Self { window, player, observer })
        }
    }

    pub fn state(&self) -> VideoState {
        // SAFETY: 只读取播放状态
        unsafe {
            let Some(item) = self.player.currentItem() else {
                return VideoState::Failed("没有可播放的内容".into());
            };
            match item.status() {
                AVPlayerItemStatus::ReadyToPlay => {
                    let size = item.presentationSize();
                    VideoState::Ready { width: size.width, height: size.height }
                }
                AVPlayerItemStatus::Failed => VideoState::Failed(
                    item.error().map_or("无法播放".into(), |e| e.localizedDescription().to_string()),
                ),
                _ => VideoState::Loading,
            }
        }
    }

    /// 显示并开始播放，不抢焦点
    pub fn show(&self) {
        self.window.orderFrontRegardless();
        self.play();
    }

    pub fn play(&self) {
        // SAFETY: 主线程调用
        unsafe { self.player.play() }
    }

    pub fn pause(&self) {
        // SAFETY: 同上
        unsafe { self.player.pause() }
    }

    pub fn set_muted(&self, muted: bool) {
        // SAFETY: 只影响这个播放器，不改系统音量
        unsafe { self.player.setMuted(muted) }
    }

    /// 跳到第几秒
    pub fn seek(&self, seconds: f64) {
        // SAFETY: 时间由系统函数构造；超出范围时播放器自己处理
        unsafe { self.player.seekToTime(CMTime::with_seconds(seconds.max(0.0), 600)) }
    }

    /// 如「播放中 0:12 / 1:30」
    pub fn progress(&self) -> String {
        // SAFETY: 只读取播放状态
        let (now, total, playing, muted) = unsafe {
            let total = self.player.currentItem().map_or(f64::NAN, |i| i.duration().seconds());
            (self.player.currentTime().seconds(), total, self.player.rate() > 0.0, self.player.isMuted())
        };
        let clock = |s: f64| if s.is_finite() { format!("{}:{:02}", s as u64 / 60, s as u64 % 60) } else { "?".into() };
        let state = if playing { "播放中" } else { "已暂停" };
        format!("{state} {} / {}{}", clock(now), clock(total), if muted { "，静音" } else { "" })
    }

    /// 窗口位置（左上角为原点）
    pub fn frame(&self) -> ScreenGeometry {
        let f = self.window.frame();
        ScreenGeometry {
            x: f.origin.x,
            y: self.screen_height() - f.origin.y - f.size.height,
            width: f.size.width,
            height: f.size.height,
        }
    }

    pub fn set_frame(&self, g: &ScreenGeometry) {
        let origin = NSPoint::new(g.x, self.screen_height() - g.y - g.height);
        self.window.setFrame_display_animate(NSRect::new(origin, NSSize::new(g.width, g.height)), true, false);
    }

    /// 用户拖边缩放时保持画面比例
    pub fn set_aspect(&self, width: f64, height: f64) {
        self.window.setContentAspectRatio(NSSize::new(width, height));
    }

    /// AppKit 的坐标以主显示器左下角为原点
    fn screen_height(&self) -> f64 {
        NSScreen::screens(self.window.mtm()).firstObject().map_or(0.0, |s| s.frame().size.height)
    }
}

impl Drop for VideoWindow {
    fn drop(&mut self) {
        self.pause();
        // SAFETY: observer 是注册时返回的对象，只移除一次；先移除再关闭，避免重复通知
        unsafe { NSNotificationCenter::defaultCenter().removeObserver((*self.observer).as_ref()) };
        self.window.close();
    }
}
