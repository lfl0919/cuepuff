//! 平台相关能力。窗口层面的能力（不出现在截图中、鼠标穿透、不抢焦点）
//! 通过 winit 跨平台实现，见 `ui.rs`；这里只放 winit 覆盖不到的部分。

/// 视频的加载状态
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub enum VideoState {
    Loading,
    /// 只有声音时宽高为 0
    Ready { width: f64, height: f64 },
    Failed(String),
}

/// 透明底的正方形图片，RGBA 预乘
pub struct Bitmap {
    pub size: u32,
    pub rgba: Vec<u8>,
}

/// 开机自动启动的状态
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub enum Autostart {
    On,
    Off,
    /// 已登记，但用户在系统设置里关掉了
    NeedsApproval,
    /// 不是以打包后的应用运行，无法设置
    Unavailable,
}

/// 麦克风授权状态
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub enum Microphone {
    Allowed,
    Denied,
    /// 还没问过用户，可以调用 `request_microphone` 弹出系统授权窗口
    NotAsked,
}

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
mod macos_video;
#[cfg(target_os = "macos")]
pub use macos_video::VideoWindow;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

#[cfg(not(target_os = "macos"))]
#[cfg_attr(windows, allow(dead_code))]
mod other;
#[cfg(not(any(target_os = "macos", windows)))]
pub use other::*;
