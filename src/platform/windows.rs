//! Windows 实现。还没有的部分（视频、系统图片解码）用 `other.rs` 里的占位。

use std::cell::Cell;

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, HWND, POINT};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetForegroundWindow, GetWindowThreadProcessId, HWND_NOTOPMOST, HWND_TOPMOST, IsWindow, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SetForegroundWindow, SetWindowPos,
};
use windows::core::{PCWSTR, w};

pub use super::other::{
    VideoWindow, decode_image, microphone, missing_permissions, permission_status, request_accessibility,
    request_microphone,
};
use super::{Autostart, Bitmap};

thread_local! {
    /// 唤起输入条之前的前台窗口
    static PREVIOUS: Cell<isize> = const { Cell::new(0) };
}

/// 唤起输入条之前调用：记住用户正在用的窗口。必须在主线程调用。
pub fn remember_frontmost_app() {
    // SAFETY: 只查询窗口句柄和它所属的进程
    unsafe {
        let window = GetForegroundWindow();
        let mut pid = 0;
        GetWindowThreadProcessId(window, Some(&mut pid));
        // 前台是自己的窗口：保留之前记住的
        if !window.is_invalid() && pid != std::process::id() {
            PREVIOUS.set(window.0 as isize);
        }
    }
}

/// 隐藏输入条后调用：把焦点还给之前的窗口。必须在主线程调用。
pub fn restore_frontmost_app() {
    let window = HWND(PREVIOUS.get() as *mut _);
    // SAFETY: 窗口可能已经关闭，先确认仍然有效
    unsafe {
        if !window.is_invalid() && IsWindow(Some(window)).as_bool() && !SetForegroundWindow(window).as_bool() {
            tracing::debug!("系统没有允许切回之前的窗口");
        }
    }
}

/// 把窗口放到其他应用的窗口前面，但不激活本程序：用户正在打字的应用不会失去焦点
pub fn order_front(window: &slint::winit_030::winit::window::Window) {
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(handle) = window.window_handle() else { return };
    if let RawWindowHandle::Win32(h) = handle.as_raw() {
        let hwnd = HWND(h.hwnd.get() as *mut _);
        let flags = SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW;
        // 后台程序直接放到最前会被系统忽略，先置顶再取消才有效
        // SAFETY: winit 保证窗口存活期间句柄有效
        unsafe {
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
            let _ = SetWindowPos(hwnd, Some(HWND_NOTOPMOST), 0, 0, 0, 0, flags);
        }
    }
}

/// 鼠标在主显示器上的位置（逻辑坐标）
pub fn mouse_position() -> Option<(f64, f64)> {
    let mut p = POINT::default();
    // SAFETY: 只读取鼠标位置和系统缩放
    let scale = unsafe {
        GetCursorPos(&mut p).ok()?;
        f64::from(GetDpiForSystem()) / 96.0
    };
    Some((f64::from(p.x) / scale, f64::from(p.y) / scale))
}

/// 发布版才能设置开机启动，避免登记到开发目录里的程序
pub fn is_bundled() -> bool {
    !cfg!(debug_assertions)
}

const RUN: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
/// 用户在任务管理器「启动应用」里的开关存在这里
const APPROVED: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run");
const NAME: PCWSTR = w!("CuePuff");

fn startup_command() -> Option<Vec<u16>> {
    let exe = std::env::current_exe().ok()?;
    Some(format!("\"{}\"", exe.display()).encode_utf16().chain([0]).collect())
}

pub fn autostart() -> Autostart {
    if !is_bundled() {
        return Autostart::Unavailable;
    }
    let mut saved = [0u16; 1024];
    let mut size = size_of_val(&saved) as u32;
    let mut approved = [0u8; 12];
    let mut approved_size = approved.len() as u32;
    // SAFETY: 缓冲区和长度对应，系统最多写入这么多字节
    unsafe {
        let found = RegGetValueW(
            HKEY_CURRENT_USER, RUN, NAME, RRF_RT_REG_SZ, None, Some(saved.as_mut_ptr().cast()), Some(&mut size),
        );
        let len = size as usize / 2;
        // 程序换了位置时旧记录打不开，算没有开启
        if found.is_err() || startup_command().is_none_or(|c| saved[..len] != c[..]) {
            return Autostart::Off;
        }
        let read = RegGetValueW(
            HKEY_CURRENT_USER, APPROVED, NAME, RRF_RT_REG_BINARY, None, Some(approved.as_mut_ptr().cast()),
            Some(&mut approved_size),
        );
        // 第一个字节是奇数表示被用户关掉
        if read.is_ok() && approved[0] & 1 == 1 { Autostart::NeedsApproval } else { Autostart::On }
    }
}

/// 写入或删除当前用户的启动项。只在用户于设置窗口里切换开关并保存时调用。
pub fn set_autostart(on: bool) -> Result<(), String> {
    // SAFETY: 字符串以 0 结尾，长度按字节计算
    let result = unsafe {
        if on {
            let command = startup_command().ok_or("找不到程序的位置")?;
            RegSetKeyValueW(
                HKEY_CURRENT_USER, RUN, NAME, REG_SZ.0, Some(command.as_ptr().cast()), size_of_val(&command[..]) as u32,
            )
        } else {
            match RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN, NAME) {
                e if e == ERROR_FILE_NOT_FOUND => return Ok(()),
                r => r,
            }
        }
    };
    result.ok().map_err(|e| format!("设置开机自动启动失败：{}", e.message()))
}

/// 打开系统设置里的麦克风权限页（Windows 没有其他需要授权的项）
pub fn open_privacy_pane(_pane: &str) {
    let _ = std::process::Command::new("explorer").arg("ms-settings:privacy-microphone").spawn();
}

/// 用系统字体把 emoji 画成图片。渲染库（femtovg）画不出约 46px 以上的彩色字形。
pub fn draw_emoji(text: &str) -> Option<Bitmap> {
    match draw_emoji_inner(text) {
        Ok(b) => Some(b),
        Err(e) => {
            tracing::warn!("画 emoji 失败: {}", e.message());
            None
        }
    }
}

fn draw_emoji_inner(text: &str) -> windows::core::Result<Bitmap> {
    use windows::Win32::Graphics::Direct2D::Common::{
        D2D_RECT_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
    };
    use windows::Win32::Graphics::Direct2D::{
        D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_RENDER_TARGET_PROPERTIES,
        D2D1CreateFactory, ID2D1Factory,
    };
    use windows::Win32::Graphics::DirectWrite::{
        DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_NORMAL,
        DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER,
        DWRITE_WORD_WRAPPING_NO_WRAP, DWriteCreateFactory, IDWriteFactory,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory, WICBitmapCacheOnLoad,
    };
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx};
    const SIZE: u32 = 256;

    let wide: Vec<u16> = text.encode_utf16().collect();
    // SAFETY: 各接口按文档顺序调用，像素缓冲区大小与位图一致
    unsafe {
        // 界面线程通常已经初始化过，重复初始化没有影响
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let bitmap = wic.CreateBitmap(SIZE, SIZE, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad)?;
        let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
        let target = d2d.CreateWicBitmapRenderTarget(
            &bitmap,
            &D2D1_RENDER_TARGET_PROPERTIES {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                ..Default::default()
            },
        )?;
        let write: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
        // 字形比字号宽，留一点边
        let format = write.CreateTextFormat(
            w!("Segoe UI Emoji"), None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL,
            SIZE as f32 * 0.68, w!("zh-CN"),
        )?;
        format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
        format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        let brush = target.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 1.0 }, None)?;
        let area = D2D_RECT_F { left: 0.0, top: 0.0, right: SIZE as f32, bottom: SIZE as f32 };
        target.BeginDraw();
        target.Clear(Some(&D2D1_COLOR_F::default()));
        target.DrawText(
            &wide, &format, &area, &brush, D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT, DWRITE_MEASURING_MODE_NATURAL,
        );
        target.EndDraw(None, None)?;

        let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];
        bitmap.CopyPixels(std::ptr::null(), SIZE * 4, &mut rgba)?;
        for p in rgba.chunks_exact_mut(4) {
            p.swap(0, 2); // BGRA → RGBA
        }
        Ok(Bitmap { size: SIZE, rgba })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 彩色、四周不被裁掉（Windows 的字体里没有国旗，不测）
    #[test]
    fn emoji_is_drawn_in_color() {
        for text in ["🍲", "👨‍👩‍👧"] {
            let b = draw_emoji(text).unwrap();
            let n = b.size as usize;
            let px = |x: usize, y: usize| &b.rgba[(y * n + x) * 4..][..4];
            let colored = (0..n * n).filter(|i| {
                let p = px(i % n, i / n);
                p[3] > 200 && p[0].abs_diff(p[2]) > 40
            });
            assert!(colored.count() > n * n / 50, "{text} 应该是彩色的");
            let edge = (0..n).filter(|&i| [px(i, 0), px(i, n - 1), px(0, i), px(n - 1, i)].iter().any(|p| p[3] > 0));
            assert!(edge.count() < n / 10, "{text} 被边缘裁掉了");
        }
    }

    /// 会改当前用户的启动项，只在云端手动指定时运行
    #[test]
    #[ignore]
    fn autostart_round_trip() {
        set_autostart(true).unwrap();
        assert_eq!(autostart(), Autostart::On);
        set_autostart(false).unwrap();
        assert_eq!(autostart(), Autostart::Off);
        set_autostart(false).unwrap();
    }
}
