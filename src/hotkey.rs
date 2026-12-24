//! 全局快捷键。事件通过回调转发到 Slint 事件循环（主线程）处理。
//! 设置窗口保存时可重新注册，不需要重启。

use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};

use crate::config::HotkeyConfig;

#[derive(Debug, Clone, Copy)]
pub enum HotkeyAction {
    /// 唤起键按下。短按切换输入条，按住则开始说话
    TogglePressed,
    ToggleReleased,
    Stop,
}

/// 当前生效的（唤起, 紧急停止）快捷键
type Active = Arc<Mutex<Option<(HotKey, HotKey)>>>;

/// 必须在主线程创建并保持存活，否则快捷键会被注销。
pub struct Hotkeys {
    manager: GlobalHotKeyManager,
    active: Active,
}

/// 校验快捷键格式，返回 (唤起, 紧急停止)
pub fn parse(cfg: &HotkeyConfig) -> Result<(HotKey, HotKey)> {
    let toggle: HotKey = cfg.toggle.parse().with_context(|| format!("唤起快捷键格式错误: {}", cfg.toggle))?;
    let stop: HotKey = cfg.stop.parse().with_context(|| format!("紧急停止快捷键格式错误: {}", cfg.stop))?;
    if toggle == stop {
        anyhow::bail!("唤起和紧急停止不能用同一个快捷键");
    }
    Ok((toggle, stop))
}

impl Hotkeys {
    pub fn new(on_action: impl Fn(HotkeyAction) + Send + Sync + 'static) -> Result<Self> {
        let manager = GlobalHotKeyManager::new().context("初始化全局快捷键失败")?;
        let active: Active = Arc::default();
        let current = active.clone();
        GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
            let Some((toggle, stop)) = *current.lock().unwrap() else {
                return;
            };
            if event.id == toggle.id() {
                on_action(match event.state {
                    HotKeyState::Pressed => HotkeyAction::TogglePressed,
                    HotKeyState::Released => HotkeyAction::ToggleReleased,
                });
            } else if event.id == stop.id() && event.state == HotKeyState::Pressed {
                on_action(HotkeyAction::Stop);
            }
        }));
        Ok(Self { manager, active })
    }

    /// 暂时注销快捷键（录制新快捷键时用，否则按键会被系统拦走）。用 `apply` 恢复。
    pub fn suspend(&self) {
        if let Some((t, s)) = self.active.lock().unwrap().take() {
            let _ = self.manager.unregister_all(&[t, s]);
        }
    }

    /// 注册（或替换为）新的快捷键。失败时恢复原来的快捷键。
    pub fn apply(&self, cfg: &HotkeyConfig) -> Result<()> {
        let (toggle, stop) = parse(cfg)?;
        let mut active = self.active.lock().unwrap();
        let previous = active.take();
        if let Some((t, s)) = previous {
            let _ = self.manager.unregister_all(&[t, s]);
        }
        if let Err(e) = self.manager.register_all(&[toggle, stop]) {
            let _ = self.manager.unregister_all(&[toggle, stop]);
            if let Some((t, s)) = previous
                && self.manager.register_all(&[t, s]).is_ok()
            {
                *active = previous;
            }
            return Err(e).with_context(|| {
                format!("注册快捷键失败（可能被其他程序占用）: {} / {}", cfg.toggle, cfg.stop)
            });
        }
        *active = Some((toggle, stop));
        Ok(())
    }
}
