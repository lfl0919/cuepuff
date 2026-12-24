//! 还没有实现的平台能力。Windows 只用到其中一部分，其余在 `windows.rs`。

pub fn remember_frontmost_app() {}

pub fn restore_frontmost_app() {}

/// Windows 上不需要额外授权
pub fn missing_permissions() -> Vec<&'static str> {
    Vec::new()
}

pub fn permission_status() -> (bool, bool) {
    (true, true)
}

pub fn open_privacy_pane(_pane: &str) {}

/// Windows 上桌面程序默认可用麦克风；被系统设置禁用时打开设备会报错
pub fn microphone() -> super::Microphone {
    super::Microphone::Allowed
}

pub fn request_microphone() {}

pub fn autostart() -> super::Autostart {
    super::Autostart::Unavailable
}

pub fn set_autostart(_on: bool) -> Result<(), String> {
    Err("这个系统上还不支持开机自动启动".into())
}

pub fn is_bundled() -> bool {
    false
}

pub fn request_accessibility() {}

pub fn draw_emoji(_text: &str) -> Option<super::Bitmap> {
    None
}

pub fn mouse_position() -> Option<(f64, f64)> {
    None
}

/// 系统解码器兜底，目前只有 macOS 需要（HEIC 等）
pub fn decode_image(_bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    None
}

/// TODO(P3)：用 Media Foundation 播放视频
pub struct VideoWindow;

impl VideoWindow {
    pub fn open(_: &str, _: &str, _: bool, _: impl Fn() + 'static) -> Result<Self, String> {
        Err("这个系统上还不支持播放视频".into())
    }
    pub fn state(&self) -> super::VideoState {
        super::VideoState::Loading
    }
    pub fn show(&self) {}
    pub fn play(&self) {}
    pub fn pause(&self) {}
    pub fn set_muted(&self, _: bool) {}
    pub fn seek(&self, _: f64) {}
    pub fn progress(&self) -> String {
        String::new()
    }
    pub fn frame(&self) -> crate::computer::ScreenGeometry {
        crate::computer::ScreenGeometry { x: 0.0, y: 0.0, width: 1.0, height: 1.0 }
    }
    pub fn set_frame(&self, _: &crate::computer::ScreenGeometry) {}
    pub fn set_aspect(&self, _: f64, _: f64) {}
}

pub fn order_front(window: &slint::winit_030::winit::window::Window) {
    window.focus_window();
}
