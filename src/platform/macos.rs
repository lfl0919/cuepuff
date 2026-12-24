use std::cell::RefCell;

use objc2::rc::Retained;
use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication, NSWorkspace};
use objc2_av_foundation::{AVAuthorizationStatus, AVCaptureDevice, AVMediaTypeAudio};

use objc2_foundation::{NSBundle, NSDictionary, NSNumber, NSString};
use objc2_service_management::{SMAppService, SMAppServiceStatus};

use super::{Autostart, Bitmap, Microphone};

thread_local! {
    /// 唤起输入条之前的前台应用。Agent 要操作的是它，提交指令后把焦点还给它。
    static PREVIOUS_APP: RefCell<Option<Retained<NSRunningApplication>>> = const { RefCell::new(None) };
}

/// 在显示输入条之前调用：记住当前前台应用。必须在主线程调用。
pub fn remember_frontmost_app() {
    let app = NSWorkspace::sharedWorkspace().frontmostApplication();
    let own_pid = std::process::id() as i32;
    if app.as_ref().is_some_and(|a| a.processIdentifier() == own_pid) {
        return; // 前台是自己的窗口：保留之前记住的应用
    }
    tracing::debug!("记住前台应用: {:?}", app.as_ref().and_then(|a| a.localizedName()).map(|n| n.to_string()));
    PREVIOUS_APP.with(|p| *p.borrow_mut() = app);
}

/// 隐藏输入条后调用：把焦点还给之前的前台应用。必须在主线程调用。
pub fn restore_frontmost_app() {
    PREVIOUS_APP.with(|p| {
        if let Some(app) = p.borrow().as_ref() {
            tracing::debug!("切回前台应用: {:?}", app.localizedName().map(|n| n.to_string()));
            #[allow(deprecated)]
            app.activateWithOptions(NSApplicationActivationOptions::ActivateIgnoringOtherApps);
        }
    });
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: *const std::ffi::c_void) -> bool;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
}

/// 检查操作电脑所需的系统权限，返回缺少的权限名称。
/// 缺少屏幕录制权限时会触发一次系统授权弹窗（系统只会弹一次）。
pub fn missing_permissions() -> Vec<&'static str> {
    let mut missing = Vec::new();
    // SAFETY: 无参数的系统查询函数
    unsafe {
        if !AXIsProcessTrusted() {
            missing.push("辅助功能");
        }
        if !CGPreflightScreenCaptureAccess() {
            CGRequestScreenCaptureAccess();
            missing.push("屏幕录制");
        }
    }
    missing
}

/// 当前授权状态（辅助功能, 屏幕录制），只查询，不弹窗
pub fn permission_status() -> (bool, bool) {
    // SAFETY: 无参数的系统查询函数
    unsafe { (AXIsProcessTrusted(), CGPreflightScreenCaptureAccess()) }
}

/// 麦克风授权状态，只查询，不弹窗
pub fn microphone() -> Microphone {
    // SAFETY: AVMediaTypeAudio 是系统常量，查询函数接受它作为参数
    let status = unsafe {
        let Some(audio) = AVMediaTypeAudio else { return Microphone::Denied };
        AVCaptureDevice::authorizationStatusForMediaType(audio)
    };
    match status {
        AVAuthorizationStatus::Authorized => Microphone::Allowed,
        AVAuthorizationStatus::NotDetermined => Microphone::NotAsked,
        _ => Microphone::Denied,
    }
}

/// 弹出系统的麦克风授权窗口（由用户决定是否允许）
pub fn request_microphone() {
    let handler = block2::RcBlock::new(|granted: objc2::runtime::Bool| {
        tracing::info!("麦克风授权结果: {}", granted.as_bool());
    });
    // SAFETY: 回调只写日志，可以在任意线程执行
    unsafe {
        if let Some(audio) = AVMediaTypeAudio {
            AVCaptureDevice::requestAccessForMediaType_completionHandler(audio, &handler);
        }
    }
}

/// 用系统字体把 emoji 画成图片。渲染库（femtovg）画不出约 46px 以上的彩色字形。
pub fn draw_emoji(text: &str) -> Option<Bitmap> {
    use objc2::runtime::AnyObject;
    use objc2_app_kit::{
        NSBitmapImageRep, NSDeviceRGBColorSpace, NSFont, NSFontAttributeName, NSGraphicsContext, NSStringDrawing,
    };
    use objc2_foundation::NSPoint;
    const SIZE: u32 = 256;

    let side = SIZE as isize;
    // SAFETY: 传空指针由系统分配像素内存；参数描述的是 8 位 RGBA；下面只在它存活期间读取
    unsafe {
        let bitmap = NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            <NSBitmapImageRep as objc2::AnyThread>::alloc(),
            std::ptr::null_mut(), side, side, 8, 4, true, false, NSDeviceRGBColorSpace, side * 4, 32,
        )?;
        let context = NSGraphicsContext::graphicsContextWithBitmapImageRep(&bitmap)?;
        // 字形比字号略宽，留一点边
        let font = NSFont::systemFontOfSize(f64::from(SIZE) * 0.78);
        let font: &AnyObject = &font;
        let attributes = NSDictionary::from_slices(&[NSFontAttributeName], &[font]);
        let string = NSString::from_str(text);
        let measured = string.sizeWithAttributes(Some(&attributes));
        let origin = NSPoint::new(
            (f64::from(SIZE) - measured.width) / 2.0,
            (f64::from(SIZE) - measured.height) / 2.0,
        );
        NSGraphicsContext::saveGraphicsState_class();
        NSGraphicsContext::setCurrentContext(Some(&context));
        string.drawAtPoint_withAttributes(origin, Some(&attributes));
        context.flushGraphics();
        NSGraphicsContext::restoreGraphicsState_class();

        let data = bitmap.bitmapData();
        if data.is_null() {
            return None;
        }
        let rgba = std::slice::from_raw_parts(data, (SIZE * SIZE * 4) as usize).to_vec();
        Some(Bitmap { size: SIZE, rgba })
    }
}

/// 把窗口放到其他应用的窗口前面，但不激活本程序：用户正在打字的应用不会失去焦点
pub fn order_front(window: &slint::winit_030::winit::window::Window) {
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(handle) = window.window_handle() else { return };
    if let RawWindowHandle::AppKit(h) = handle.as_raw() {
        // SAFETY: winit 保证窗口存活期间 ns_view 有效；这里在主线程
        let view: &objc2_app_kit::NSView = unsafe { h.ns_view.cast().as_ref() };
        if let Some(w) = view.window() {
            w.orderFrontRegardless();
        }
    }
}

/// 鼠标在屏幕上的位置（逻辑坐标，主显示器左上角为原点）
pub fn mouse_position() -> Option<(f64, f64)> {
    let mtm = objc2::MainThreadMarker::new()?;
    let height = objc2_app_kit::NSScreen::screens(mtm).firstObject()?.frame().size.height;
    let p = objc2_app_kit::NSEvent::mouseLocation();
    Some((p.x, height - p.y))
}

/// 用系统解码器读取图片（HEIC 等 `image` 库不支持的格式），返回宽、高、RGBA
pub fn decode_image(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    use objc2_app_kit::{NSBitmapImageRep, NSDeviceRGBColorSpace, NSGraphicsContext};
    use objc2_foundation::{NSData, NSPoint, NSRect, NSSize};

    let source = NSBitmapImageRep::imageRepWithData(&NSData::with_bytes(bytes))?;
    let (w, h) = (source.pixelsWide(), source.pixelsHigh());
    if w <= 0 || h <= 0 {
        return None;
    }
    // 直接按上限尺寸绘制，避免超大照片占用过多内存
    let k = (2560.0 / w.max(h) as f64).min(1.0);
    let (w, h) = (((w as f64 * k) as isize).max(1), ((h as f64 * k) as isize).max(1));
    // SAFETY: 传空指针由系统分配像素内存；参数描述的是 8 位 RGBA；下面只在它存活期间读取
    unsafe {
        let bitmap = NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            <NSBitmapImageRep as objc2::AnyThread>::alloc(),
            std::ptr::null_mut(), w, h, 8, 4, true, false, NSDeviceRGBColorSpace, w * 4, 32,
        )?;
        let context = NSGraphicsContext::graphicsContextWithBitmapImageRep(&bitmap)?;
        NSGraphicsContext::saveGraphicsState_class();
        NSGraphicsContext::setCurrentContext(Some(&context));
        let ok = source.drawInRect(NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w as f64, h as f64)));
        context.flushGraphics();
        NSGraphicsContext::restoreGraphicsState_class();
        let data = bitmap.bitmapData();
        if !ok || data.is_null() {
            return None;
        }
        Some((w as u32, h as u32, std::slice::from_raw_parts(data, (w * h * 4) as usize).to_vec()))
    }
}

/// 是否以打包后的 .app 运行（而不是 cargo run）
pub fn is_bundled() -> bool {
    NSBundle::mainBundle().bundlePath().to_string().ends_with(".app")
}

pub fn autostart() -> Autostart {
    if !is_bundled() {
        return Autostart::Unavailable;
    }
    // SAFETY: 只查询登录项状态
    match unsafe { SMAppService::mainAppService().status() } {
        SMAppServiceStatus::Enabled => Autostart::On,
        SMAppServiceStatus::RequiresApproval => Autostart::NeedsApproval,
        _ => Autostart::Off,
    }
}

/// 登记或取消登录项。只在用户于设置窗口里切换开关并保存时调用。
pub fn set_autostart(on: bool) -> Result<(), String> {
    // SAFETY: 登记的是应用自己
    let result = unsafe {
        let service = SMAppService::mainAppService();
        if on { service.registerAndReturnError() } else { service.unregisterAndReturnError() }
    };
    result.map_err(|e| format!("设置开机自动启动失败：{}", e.localizedDescription()))
}

/// 请求辅助功能权限：系统会弹窗，并把本应用加进「辅助功能」列表，用户自己打开开关
pub fn request_accessibility() {
    let key = NSString::from_str("AXTrustedCheckOptionPrompt");
    let options = NSDictionary::from_slices(&[&*key], &[&*NSNumber::new_bool(true)]);
    // SAFETY: NSDictionary 与 CFDictionary 可以直接互换
    unsafe {
        AXIsProcessTrustedWithOptions(Retained::as_ptr(&options).cast());
    }
}

/// 打开「系统设置 → 隐私与安全性」的对应页面（只打开页面，不修改设置）
pub fn open_privacy_pane(pane: &str) {
    let url = format!("x-apple.systempreferences:com.apple.preference.security?{pane}");
    let _ = std::process::Command::new("open").arg(url).spawn();
}

#[cfg(test)]
mod tests {
    /// 系统解码兜底：把 PNG 交给它，尺寸和颜色都要对
    #[test]
    fn system_decoder_reads_pixels() {
        let img = image::RgbaImage::from_fn(6, 4, |_, y| image::Rgba([if y < 2 { 255 } else { 0 }, 0, 0, 255]));
        let mut png = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
        let (w, h, rgba) = super::decode_image(&png).unwrap();
        assert_eq!((w, h, rgba.len()), (6, 4, 96));
        // 上半红、下半黑：没有上下颠倒
        assert!(rgba[0] > 200 && rgba[92] < 60, "{rgba:?}");
        assert!(super::decode_image(b"not an image").is_none());
    }

    /// 彩色、居中、四周不被裁掉；组合 emoji 也要能画
    #[test]
    fn emoji_is_drawn_in_color() {
        for text in ["🍲", "👨‍👩‍👧", "🇨🇳"] {
            let b = super::draw_emoji(text).unwrap();
            let n = b.size as usize;
            assert_eq!(b.rgba.len(), n * n * 4);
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
}
