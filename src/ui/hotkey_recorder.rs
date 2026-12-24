//! 设置窗口里「点一下，再按组合键」修改快捷键。
//!
//! 用 winit 的物理按键事件，而不是 Slint 的按键文字：macOS 上 Option + 字母会变成特殊字符。

use std::cell::Cell;

use slint::winit_030::{EventResult, WinitWindowAccessor, winit};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use winit::event::{ElementState, WindowEvent};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};

use super::{App, post};
use crate::SettingsWindow;
use crate::config::HotkeyConfig;
use crate::hotkey;

thread_local! {
    /// 正在录制哪个快捷键：-1 无，0 唤起，1 紧急停止
    static RECORDING: Cell<i32> = const { Cell::new(-1) };
    static MODIFIERS: Cell<ModifiersState> = const { Cell::new(ModifiersState::empty()) };
}

pub(super) fn wire(w: &SettingsWindow) {
    w.on_record_hotkey(|which| post(move |app| app.record_hotkey(which)));
    w.window().on_winit_window_event(|_, event| {
        if let WindowEvent::ModifiersChanged(m) = event {
            MODIFIERS.set(m.state());
        }
        if RECORDING.get() < 0 {
            return EventResult::Propagate;
        }
        match event {
            WindowEvent::KeyboardInput { event, .. } => {
                if event.state == ElementState::Pressed
                    && !event.repeat
                    && let PhysicalKey::Code(code) = event.physical_key
                {
                    let mods = MODIFIERS.get();
                    post(move |app| app.hotkey_pressed(code, mods));
                }
                EventResult::PreventDefault
            }
            WindowEvent::Focused(false) | WindowEvent::CloseRequested => {
                post(|app| app.stop_hotkey_recording());
                EventResult::Propagate
            }
            _ => EventResult::Propagate,
        }
    });
}

pub(super) fn show_keys(w: &SettingsWindow, cfg: &HotkeyConfig) {
    let keys = |s: &str| ModelRc::new(VecModel::from(key_labels(s, cfg!(target_os = "macos"))));
    w.set_hotkey_toggle_keys(keys(&cfg.toggle));
    w.set_hotkey_stop_keys(keys(&cfg.stop));
}

impl App {
    fn record_hotkey(&self, which: i32) {
        if RECORDING.get() == which {
            return self.stop_hotkey_recording();
        }
        // 当前快捷键先注销，否则按下时会被系统拦走，收不到按键
        if let Some(h) = &self.hotkeys {
            h.suspend();
        }
        RECORDING.set(which);
        if let Some(w) = self.settings.borrow().as_ref() {
            w.set_hotkey_recording(which);
            super::settings::set_status(w, "", true);
        }
    }

    /// 结束录制，恢复当前生效的快捷键（新的要点「保存」才生效）
    pub(super) fn stop_hotkey_recording(&self) {
        if RECORDING.replace(-1) < 0 {
            return;
        }
        if let Some(h) = &self.hotkeys
            && let Err(e) = h.apply(&self.cfg.borrow().hotkey)
        {
            tracing::warn!("恢复快捷键失败: {e:#}");
        }
        if let Some(w) = self.settings.borrow().as_ref() {
            w.set_hotkey_recording(-1);
        }
    }

    fn hotkey_pressed(&self, code: KeyCode, mods: ModifiersState) {
        let which = RECORDING.get();
        if which < 0 || is_modifier(code) {
            return; // 只按了修饰键：继续等
        }
        if code == KeyCode::Escape && mods.is_empty() {
            return self.stop_hotkey_recording();
        }
        let settings = self.settings.borrow();
        let Some(w) = settings.as_ref() else { return };
        let Some(text) = hotkey_text(code, mods) else {
            return super::settings::set_status(w, "请同时按住 Cmd、Ctrl 或 Option（Alt），或者用 F1～F20", false);
        };
        let mut draft = self.hotkey_draft.borrow().clone();
        *(if which == 0 { &mut draft.toggle } else { &mut draft.stop }) = text;
        if let Err(e) = hotkey::parse(&draft) {
            return super::settings::set_status(w, &format!("{e:#}"), false);
        }
        show_keys(w, &draft);
        *self.hotkey_draft.borrow_mut() = draft;
        super::settings::set_status(w, "点「保存」后生效", true);
        drop(settings);
        self.stop_hotkey_recording();
    }
}

fn is_modifier(code: KeyCode) -> bool {
    use KeyCode::*;
    matches!(
        code,
        AltLeft | AltRight | ControlLeft | ControlRight | ShiftLeft | ShiftRight | SuperLeft | SuperRight | CapsLock | Fn
    )
}

/// 按键 → 配置里的写法，如 `Alt+Space`。普通按键必须带修饰键，否则会影响正常打字。
fn hotkey_text(code: KeyCode, mods: ModifiersState) -> Option<String> {
    let name = format!("{code:?}");
    let function_key = name.strip_prefix('F').is_some_and(|n| n.parse::<u8>().is_ok());
    if !(function_key || mods.super_key() || mods.control_key() || mods.alt_key()) {
        return None;
    }
    let key = name.strip_prefix("Key").or(name.strip_prefix("Digit")).unwrap_or(&name);
    let mut parts = Vec::new();
    for (on, name) in [
        (mods.super_key(), if cfg!(target_os = "macos") { "Cmd" } else { "Super" }),
        (mods.control_key(), "Ctrl"),
        (mods.alt_key(), "Alt"),
        (mods.shift_key(), "Shift"),
    ] {
        if on {
            parts.push(name);
        }
    }
    parts.push(key);
    Some(parts.join("+"))
}

/// `Cmd+Shift+Escape` → 键帽上的文字
fn key_labels(hotkey: &str, mac: bool) -> Vec<SharedString> {
    hotkey
        .split('+')
        .map(str::trim)
        .map(|k| {
            let label = match k.to_ascii_uppercase().as_str() {
                "CMD" | "COMMAND" | "SUPER" | "META" => if mac { "⌘" } else { "Win" },
                "ALT" | "OPTION" => if mac { "⌥" } else { "Alt" },
                "CTRL" | "CONTROL" => if mac { "⌃" } else { "Ctrl" },
                "SHIFT" => if mac { "⇧" } else { "Shift" },
                "SPACE" => if mac { "空格" } else { "Space" },
                "ESCAPE" | "ESC" => "Esc",
                "ENTER" => "Enter",
                "ARROWUP" | "UP" => "↑",
                "ARROWDOWN" | "DOWN" => "↓",
                "ARROWLEFT" | "LEFT" => "←",
                "ARROWRIGHT" | "RIGHT" => "→",
                "COMMA" => ",",
                "PERIOD" => ".",
                "SLASH" => "/",
                "MINUS" => "-",
                "EQUAL" => "=",
                "BACKQUOTE" => "`",
                _ => k,
            };
            label.into()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recorded_keys_are_valid_hotkeys() {
        let alt = ModifiersState::ALT;
        let cmd_shift = ModifiersState::SUPER | ModifiersState::SHIFT;
        assert_eq!(hotkey_text(KeyCode::Space, alt).as_deref(), Some("Alt+Space"));
        assert_eq!(hotkey_text(KeyCode::KeyK, alt).as_deref(), Some("Alt+K"));
        assert_eq!(hotkey_text(KeyCode::F13, ModifiersState::empty()).as_deref(), Some("F13"));
        // 会影响正常打字的不接受
        assert_eq!(hotkey_text(KeyCode::KeyA, ModifiersState::empty()), None);
        assert_eq!(hotkey_text(KeyCode::KeyA, ModifiersState::SHIFT), None);
        // 录到的写法都要能被快捷键库识别
        for code in [
            KeyCode::Space, KeyCode::Escape, KeyCode::KeyA, KeyCode::Digit1, KeyCode::ArrowUp, KeyCode::Comma,
            KeyCode::Backquote, KeyCode::Enter, KeyCode::Tab, KeyCode::F1, KeyCode::Minus, KeyCode::Slash,
        ] {
            let text = hotkey_text(code, cmd_shift).unwrap();
            let cfg = HotkeyConfig { toggle: text.clone(), stop: "F19".into() };
            assert!(hotkey::parse(&cfg).is_ok(), "{text}");
        }
    }

    #[test]
    fn labels() {
        assert_eq!(key_labels("Cmd+Shift+Escape", true), ["⌘", "⇧", "Esc"]);
        assert_eq!(key_labels("Alt+Space", false), ["Alt", "Space"]);
    }
}
