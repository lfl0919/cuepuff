//! 工具设的提醒（`Host.remind`）：到点弹出一句文字，一直留到用户点掉。不经过模型。
//!
//! 和工具窗口是否开着无关；程序没运行时错过的，下次启动补上。

use std::time::Duration;

use super::{App, Mode, bubble_height, post, voice};

/// 提醒有变化（新增、改时间），重新安排
pub fn reminders_changed() {
    post(|app| app.arrange_reminders());
}

impl App {
    /// 睡到最近的提醒；最多一分钟醒一次重新对表，电脑休眠期间计时器会停。没有提醒时不设定时器。
    pub fn arrange_reminders(&self) {
        let next = self.store.next_reminder().unwrap_or_else(|e| {
            tracing::warn!("读取提醒失败: {e:#}");
            None
        });
        let Some(due) = next else { return self.reminder_timer.stop() };
        let wait = (due - chrono::Utc::now().timestamp()).clamp(0, 60) as u64;
        self.reminder_timer.start(slint::TimerMode::SingleShot, Duration::from_millis(wait * 1000 + 50), || {
            post(|app| app.show_due_reminders())
        });
    }

    fn show_due_reminders(&self) {
        // 任务在执行时也照常弹出，不耽误提醒
        let typing = {
            let s = self.state.borrow();
            s.voice != voice::Phase::Idle || s.pending_confirm.is_some()
        };
        if typing || self.input_open() {
            // 用户正在输入或在确认危险操作：过两秒再看，提醒还在数据库里，不会丢
            self.reminder_timer.start(slint::TimerMode::SingleShot, Duration::from_secs(2), || {
                post(|app| app.show_due_reminders())
            });
            return;
        }
        let now = chrono::Utc::now().timestamp();
        let due = self.store.take_due_reminders(now).unwrap_or_default();
        let lines: Vec<String> = due.into_iter().map(|(at, text)| with_delay(&text, now - at)).collect();
        if !lines.is_empty() {
            let text = lines.join("\n");
            tracing::info!("工具提醒: {text}");
            self.hide_timer.stop();
            self.window.set_message(text.clone().into());
            self.window.set_result_ok(true);
            self.show(Mode::Result, bubble_height(&text) + 26.0 * (lines.len() - 1) as f32, true);
        }
        self.arrange_reminders();
    }
}

fn with_delay(text: &str, late_secs: i64) -> String {
    match late_secs {
        ..120 => text.to_string(),
        120..7200 => format!("{text}（晚了 {} 分钟）", late_secs / 60),
        _ => format!("{text}（晚了 {} 小时）", late_secs / 3600),
    }
}

#[cfg(test)]
mod tests {
    use super::with_delay;

    #[test]
    fn mentions_long_delays_only() {
        assert_eq!(with_delay("休息", 5), "休息");
        assert_eq!(with_delay("休息", 600), "休息（晚了 10 分钟）");
        assert_eq!(with_delay("休息", 90_000), "休息（晚了 25 小时）");
    }
}
