//! 定时唤醒：Agent 给未来的自己留一张便条，到点后程序把它叫醒，由它自己决定怎么做。
//!
//! 程序只负责准时叫醒和兜底（模型不可用时用文字提醒），不规定提醒的形式。

use chrono::{DateTime, Datelike, Duration, Local, NaiveDateTime, TimeZone, Weekday};
use serde::{Deserialize, Serialize};

/// 提前这么久叫醒，让模型有时间构思；它的动作会等到约定时间才执行
const LEAD_SECS: i64 = 45;
const MIN_REPEAT_MINUTES: u32 = 5;

/// `schedule` 工具的参数
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ScheduleRequest {
    /// create / list / cancel
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after_seconds: Option<i64>,
    /// 本地时间，如 `2026-12-24 09:00`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repeat: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub every_minutes: Option<u32>,
    /// 给用户看的一句短提醒：到点时画面还没准备好，或模型不可用时直接显示
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// 写给未来的自己：到时候要做什么、有什么背景
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Repeat {
    Never,
    Daily,
    Weekdays,
    Weekly,
    EveryMinutes(u32),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Schedule {
    pub id: i64,
    pub created_at: DateTime<Local>,
    pub due: DateTime<Local>,
    pub repeat: Repeat,
    pub title: String,
    pub note: String,
    /// 设定时用户的原话
    pub origin: String,
}

impl Schedule {
    /// 叫醒时刻。刚设定不久就到点的，最多提前一半时间，避免一设完就被叫醒。
    pub fn wake_at(&self) -> DateTime<Local> {
        let lead = ((self.due - self.created_at).num_seconds() / 2).clamp(0, LEAD_SECS);
        self.due - Duration::seconds(lead)
    }

    /// 重复提醒的下一次；错过多次只算一次，直接跳到将来
    pub fn next(&self, now: DateTime<Local>) -> Option<DateTime<Local>> {
        // 提前叫醒时约定时间还没到，也要跳过这一次
        let after = now.max(self.due);
        if let Repeat::EveryMinutes(m) = self.repeat {
            let step = i64::from(m) * 60;
            let passed = (after - self.due).num_seconds() / step + 1;
            return Some(self.due + Duration::seconds(passed * step));
        }
        let mut date = self.due.date_naive();
        // 按日期推进再套用同一个钟点，夏令时切换也不会偏移
        loop {
            date = match self.repeat {
                Repeat::Never | Repeat::EveryMinutes(_) => return None,
                Repeat::Daily | Repeat::Weekdays => date.succ_opt()?,
                Repeat::Weekly => date.checked_add_days(chrono::Days::new(7))?,
            };
            if self.repeat == Repeat::Weekdays && matches!(date.weekday(), Weekday::Sat | Weekday::Sun) {
                continue;
            }
            if let Some(t) = Local.from_local_datetime(&date.and_time(self.due.time())).earliest()
                && t > after
            {
                return Some(t);
            }
        }
    }

    pub fn describe(&self) -> String {
        let repeat = match self.repeat {
            Repeat::Never => String::new(),
            Repeat::Daily => "，每天重复".into(),
            Repeat::Weekdays => "，工作日重复".into(),
            Repeat::Weekly => "，每周重复".into(),
            Repeat::EveryMinutes(m) => format!("，每 {m} 分钟重复"),
        };
        format!("#{} {}{repeat}：{}", self.id, self.due.format("%Y-%m-%d %H:%M:%S"), self.title)
    }

    /// 叫醒时发给模型的内容
    pub fn wake_message(&self, now: DateTime<Local>) -> String {
        let late = (now - self.due).num_seconds();
        let timing = if late > 60 {
            format!("因为电脑休眠或程序没有运行，已经晚了 {} 分钟，请把这一点考虑进去。", late / 60)
        } else {
            "你现在是提前一点被叫醒的，可以先构思；画面和操作会由程序等到约定时间再执行，不用自己等待。到点时你还没准备好的话，程序会先显示那句短提醒。".into()
        };
        format!(
            "【定时唤醒】这不是用户刚说的话，是你之前给自己设的定时到了。\n约定时间：{}\n设定于：{}\n用户当时说：{}\n给用户的短提醒：{}\n你写给自己的便条：{}\n{timing}\n请按「定时与提醒」一节，自己决定现在怎么做。",
            self.due.format("%Y-%m-%d %H:%M:%S"),
            self.created_at.format("%Y-%m-%d %H:%M"),
            self.origin,
            self.title,
            self.note,
        )
    }
}

impl ScheduleRequest {
    /// 解析 create 的参数 → (约定时间, 重复方式)
    pub fn parse_create(&self, now: DateTime<Local>) -> Result<(DateTime<Local>, Repeat), String> {
        for (name, value) in [("title", &self.title), ("note", &self.note)] {
            if value.as_deref().is_none_or(|v| v.trim().is_empty()) {
                return Err(format!("缺少 {name}"));
            }
        }
        let due = match (self.after_seconds, self.at.as_deref().map(str::trim).filter(|a| !a.is_empty())) {
            (Some(s), None) if s > 0 => now
                .checked_add_signed(Duration::try_seconds(s).ok_or("after_seconds 太大")?)
                .ok_or("after_seconds 太大")?,
            (None, Some(at)) => parse_local(at)?,
            (Some(_), None) => return Err("after_seconds 必须大于 0".into()),
            _ => return Err("after_seconds 和 at 要填且只填一个".into()),
        };
        if due <= now {
            return Err(format!("{} 已经过去了，现在是 {}", due.format("%Y-%m-%d %H:%M"), now.format("%Y-%m-%d %H:%M")));
        }
        let repeat = match (self.every_minutes, self.repeat.as_deref().unwrap_or("none")) {
            (Some(m), _) if m >= MIN_REPEAT_MINUTES => Repeat::EveryMinutes(m),
            (Some(_), _) => return Err(format!("重复间隔至少 {MIN_REPEAT_MINUTES} 分钟")),
            (None, "none" | "") => Repeat::Never,
            (None, "daily") => Repeat::Daily,
            (None, "weekdays") => Repeat::Weekdays,
            (None, "weekly") => Repeat::Weekly,
            (None, other) => return Err(format!("不支持的 repeat：{other}")),
        };
        Ok((due, repeat))
    }
}

fn parse_local(text: &str) -> Result<DateTime<Local>, String> {
    let text = text.replace('T', " ");
    ["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M"]
        .iter()
        .find_map(|f| NaiveDateTime::parse_from_str(&text, f).ok())
        .and_then(|t| Local.from_local_datetime(&t).earliest())
        .ok_or_else(|| format!("看不懂时间「{text}」，请写成 2026-12-24 09:00"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Local> {
        parse_local(s).unwrap()
    }

    fn schedule(due: &str, repeat: Repeat) -> Schedule {
        Schedule { id: 1, created_at: at("2026-12-23 08:00"), due: at(due), repeat, title: "短句".into(), note: "便条".into(), origin: "原话".into() }
    }

    #[test]
    fn repeats_skip_to_the_future() {
        // 2026-12-25 是周五
        let friday = "2026-12-25 09:00";
        let next = |r, now: &str| schedule(friday, r).next(at(now)).map(|t| t.format("%m-%d %H:%M").to_string());
        // 提前 20 秒叫醒时，下一次也应该是明天，而不是当天同一时刻
        assert_eq!(next(Repeat::Daily, "2026-12-25 08:59:40").as_deref(), Some("12-26 09:00"));
        assert_eq!(next(Repeat::Weekdays, "2026-12-25 09:00:01").as_deref(), Some("12-28 09:00"));
        assert_eq!(next(Repeat::Weekly, "2026-12-25 09:00:01").as_deref(), Some("01-01 09:00"));
        // 关机三天：只补一次，然后跳到将来
        assert_eq!(next(Repeat::Daily, "2026-12-28 12:00").as_deref(), Some("12-29 09:00"));
        assert_eq!(next(Repeat::EveryMinutes(30), "2026-12-25 10:10").as_deref(), Some("12-25 10:30"));
        assert_eq!(next(Repeat::EveryMinutes(30), "2026-12-25 08:59:40").as_deref(), Some("12-25 09:30"));
        assert_eq!(next(Repeat::Never, friday), None);
    }

    #[test]
    fn wakes_a_little_early() {
        let mut s = schedule("2026-12-23 08:10", Repeat::Never);
        assert_eq!((s.due - s.wake_at()).num_seconds(), LEAD_SECS);
        s.due = s.created_at + Duration::seconds(10);
        assert_eq!((s.due - s.wake_at()).num_seconds(), 5);
    }

    #[test]
    fn parses_requests() {
        let now = at("2026-12-23 17:00");
        let req = |v: serde_json::Value| serde_json::from_value::<ScheduleRequest>(v).unwrap().parse_create(now);
        let (due, repeat) = req(serde_json::json!({ "after_seconds": 600, "title": "t", "note": "菜好了" })).unwrap();
        assert_eq!((due - now).num_seconds(), 600);
        assert_eq!(repeat, Repeat::Never);
        let (due, repeat) = req(serde_json::json!({ "at": "2026-12-24T09:00", "repeat": "weekdays", "title": "t", "note": "n" })).unwrap();
        assert_eq!((due, repeat), (at("2026-12-24 09:00"), Repeat::Weekdays));
        for bad in [
            serde_json::json!({ "after_seconds": 600, "note": "n" }),
            serde_json::json!({ "title": "t", "note": "n" }),
            serde_json::json!({ "title": "t", "note": "n", "after_seconds": 0 }),
            serde_json::json!({ "title": "t", "note": "n", "after_seconds": i64::MAX }),
            serde_json::json!({ "title": "t", "note": "n", "at": "2026-12-23 16:00" }),
            serde_json::json!({ "title": "t", "note": "n", "at": "明天" }),
            serde_json::json!({ "title": "t", "note": "n", "after_seconds": 60, "every_minutes": 1 }),
            serde_json::json!({ "title": "t", "note": "n", "after_seconds": 60, "at": "2026-12-24 09:00" }),
        ] {
            assert!(req(bad.clone()).is_err(), "{bad}");
        }
    }
}
