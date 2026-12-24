//! 托盘 / 菜单栏图标。菜单只有：设置、打开数据目录、退出（需求 §2.2）。

use anyhow::Result;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

#[derive(Debug, Clone, Copy)]
pub enum TrayAction {
    OpenSettings,
    OpenDataDir,
    Quit,
}

/// 创建托盘图标。macOS 上必须在事件循环启动后、在主线程调用。返回值需保持存活。
pub fn create(on_action: impl Fn(TrayAction) + Send + Sync + 'static) -> Result<TrayIcon> {
    let settings = MenuItem::new("设置…", true, None);
    let data_dir = MenuItem::new("打开数据目录", true, None);
    let quit = MenuItem::new("退出", true, None);
    let menu = Menu::new();
    menu.append_items(&[&settings, &data_dir, &PredefinedMenuItem::separator(), &quit])?;

    let (settings_id, data_dir_id, quit_id) =
        (settings.id().clone(), data_dir.id().clone(), quit.id().clone());
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        if event.id == settings_id {
            on_action(TrayAction::OpenSettings);
        } else if event.id == data_dir_id {
            on_action(TrayAction::OpenDataDir);
        } else if event.id == quit_id {
            on_action(TrayAction::Quit);
        }
    }));

    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_icon_templated(icon()?)
        .with_tooltip("CuePuff")
        .build()?;
    Ok(tray)
}

/// 泡芙轮廓（模板图标，macOS 会按菜单栏明暗自动着色）。由 assets/tray.svg 导出
fn icon() -> Result<Icon> {
    let image = image::load_from_memory(include_bytes!("../assets/tray.png"))?.into_rgba8();
    let (width, height) = image.dimensions();
    Ok(Icon::from_rgba(image.into_raw(), width, height)?)
}

#[cfg(test)]
mod tests {
    #[test]
    fn icon_loads() {
        super::icon().unwrap();
    }
}
