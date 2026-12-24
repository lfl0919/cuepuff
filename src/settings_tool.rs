//! Agent 读取和修改本程序自己的设置（`settings` 工具）。这里只做校验与合并。
//!
//! Agent 不能保存设置：改动填进设置窗口，用户看过后自己点「保存」，避免它把自己改坏。
//!
//! 服务商、接口地址和 API Key 不开放给 Agent：Key 不能进入对话（会发给模型），
//! 改接口地址则可能把 Key 和截图发到别处。这些由用户在设置窗口里自己改。

use serde_json::{Map, Value, json};

use crate::config::{Config, CoordMode, ProviderKind};
use crate::platform;
use crate::voice::VoiceModel;

const USER_ONLY: [&str; 3] = ["provider", "base_url", "api_key"];

/// 当前设置（给模型看，不含 API Key）
pub fn describe(cfg: &Config) -> String {
    let (accessibility, screen) = platform::permission_status();
    let text = json!({
        "可用 set 填写": values(cfg),
        "只能由用户在设置窗口修改": {
            "provider": match cfg.llm.provider {
                ProviderKind::Mock => "mock",
                ProviderKind::Anthropic => "anthropic",
                ProviderKind::Openai => "openai",
            },
            "base_url": cfg.llm.base_url,
            "api_key": if cfg.llm.api_key.is_empty() { "未填写" } else { "已填写" },
        },
        "系统权限": {
            "辅助功能": accessibility,
            "屏幕录制": screen,
            "麦克风": platform::microphone() == platform::Microphone::Allowed,
        },
    });
    serde_json::to_string_pretty(&text).unwrap_or_default()
}

/// 可修改的设置项及当前值
fn values(cfg: &Config) -> Map<String, Value> {
    let Value::Object(map) = json!({
        "model": cfg.llm.model,
        "vision": cfg.llm.vision,
        "coord_mode": cfg.llm.coord_mode,
        "reasoning_effort": if cfg.llm.reasoning_effort.is_empty() { "default" } else { &cfg.llm.reasoning_effort },
        "context_window": cfg.llm.context_window,
        "max_output_tokens": cfg.llm.max_output_tokens,
        "hotkey_toggle": cfg.hotkey.toggle,
        "hotkey_stop": cfg.hotkey.stop,
        "voice_enabled": cfg.voice.enabled,
        "voice_model": cfg.voice.model,
        "voice_language": cfg.voice.language,
        "voice_source": cfg.voice.source,
        "voice_idle_minutes": cfg.voice.idle_minutes,
        "max_steps": cfg.agent.max_steps,
        "compact_percent": (cfg.agent.compact_ratio * 100.0).round() as u32,
        "screenshot_max_edge": cfg.agent.screenshot_max_edge,
        "settle_ms": cfg.agent.settle_ms,
    }) else {
        unreachable!("json! 的对象字面量")
    };
    map
}

fn label(key: &str) -> &str {
    match key {
        "model" => "模型名称",
        "vision" => "能看图",
        "coord_mode" => "坐标格式",
        "reasoning_effort" => "推理强度",
        "context_window" => "上下文窗口",
        "max_output_tokens" => "单次最大输出",
        "hotkey_toggle" => "唤起快捷键",
        "hotkey_stop" => "紧急停止快捷键",
        "voice_enabled" => "语音输入",
        "voice_model" => "语音识别模型",
        "voice_language" => "说话的语言",
        "voice_source" => "语音模型下载源",
        "voice_idle_minutes" => "语音模型闲置释放(分钟)",
        "max_steps" => "单个任务最多步数",
        "compact_percent" => "自动压缩比例(%)",
        "screenshot_max_edge" => "截图最长边",
        "settle_ms" => "动作后等待(ms)",
        other => other,
    }
}

/// 修改项所在的设置页
pub fn page_of(key: &str) -> &'static str {
    match key {
        k if k.starts_with("hotkey_") => "hotkey",
        k if k.starts_with("voice_") => "voice",
        "max_steps" | "compact_percent" | "screenshot_max_edge" | "settle_ms" => "advanced",
        _ => "model",
    }
}

/// 把修改合并进当前配置，返回新配置和每一项变化的说明（没有变化时为空）。任何一项不合法则全部不改。
pub fn apply(current: &Config, changes: &Map<String, Value>) -> Result<(Config, Vec<String>), String> {
    let mut cfg = current.clone();
    for (key, value) in changes {
        set(&mut cfg, key, value).map_err(|e| format!("{key}：{e}"))?;
    }
    cfg.validate()?;
    let (old, new) = (values(current), values(&cfg));
    let diff = new
        .iter()
        .filter(|(k, v)| old.get(*k) != Some(*v))
        .map(|(k, v)| format!("{} {} → {}", label(k), show(k, &old[k]), show(k, v)))
        .collect();
    Ok((cfg, diff))
}

/// 设置值的显示文字，与设置窗口里的说法一致
fn show(key: &str, v: &Value) -> String {
    let named = match (key, v.as_str().unwrap_or_default()) {
        ("voice_language", "zh") => "中文",
        ("voice_language", "en") => "英语",
        ("voice_language", "auto") => "自动",
        ("coord_mode", "pixel") => "截图像素",
        ("coord_mode", "norm1000") => "0–1000",
        ("reasoning_effort", "default") => "默认",
        ("reasoning_effort", "low") => "低",
        ("reasoning_effort", "high") => "高",
        ("reasoning_effort", "max") => "最高",
        _ => "",
    };
    if !named.is_empty() {
        return named.into();
    }
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(true) => "开".into(),
        Value::Bool(false) => "关".into(),
        other => other.to_string(),
    }
}

fn set(cfg: &mut Config, key: &str, value: &Value) -> Result<(), String> {
    let text = || value.as_str().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).ok_or("需要非空字符串");
    // 有的模型会把数字和布尔值写成字符串
    let flag = || value.as_bool().or_else(|| value.as_str()?.parse().ok()).ok_or("需要 true 或 false");
    let number = || value.as_u64().or_else(|| value.as_str()?.trim().parse().ok()).ok_or("需要非负整数");
    let small = || number().and_then(|n| u32::try_from(n).map_err(|_| "数字太大"));
    let one_of = |options: &[&str]| {
        text().map_err(String::from).and_then(|t| {
            if options.contains(&t.as_str()) { Ok(t) } else { Err(format!("只能是 {}", options.join(" / "))) }
        })
    };
    match key {
        "model" => cfg.llm.model = text()?,
        "vision" => cfg.llm.vision = flag()?,
        "coord_mode" => {
            cfg.llm.coord_mode =
                if one_of(&["pixel", "norm1000"])? == "pixel" { CoordMode::Pixel } else { CoordMode::Norm1000 }
        }
        "reasoning_effort" => {
            let effort = one_of(&["default", "low", "high", "max"])?;
            cfg.llm.reasoning_effort = if effort == "default" { String::new() } else { effort };
        }
        "context_window" => cfg.llm.context_window = number()?,
        "max_output_tokens" => cfg.llm.max_output_tokens = small()?,
        "hotkey_toggle" => cfg.hotkey.toggle = text()?,
        "hotkey_stop" => cfg.hotkey.stop = text()?,
        "voice_enabled" => cfg.voice.enabled = flag()?,
        "voice_model" => {
            cfg.voice.model =
                if one_of(&["small", "large-v3-turbo"])? == "small" { VoiceModel::Small } else { VoiceModel::LargeV3Turbo }
        }
        "voice_language" => cfg.voice.language = one_of(&["zh", "en", "auto"])?,
        "voice_source" => cfg.voice.source = text()?.trim_end_matches('/').to_string(),
        "voice_idle_minutes" => cfg.voice.idle_minutes = small()?,
        "max_steps" => cfg.agent.max_steps = small()?,
        "compact_percent" => cfg.agent.compact_ratio = f64::from(small()?) / 100.0,
        "screenshot_max_edge" => cfg.agent.screenshot_max_edge = small()?,
        "settle_ms" => cfg.agent.settle_ms = number()?,
        k if USER_ONLY.contains(&k) => {
            return Err("不能由你修改。用 open 打开模型页，请用户自己填写；不要让用户把 API Key 发到对话里".into());
        }
        _ => return Err("没有这个设置项，先用 get 查看".into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(v: Value) -> Result<(Config, Vec<String>), String> {
        let mut cfg = Config::default();
        cfg.llm.api_key = "secret-key".into();
        apply(&cfg, v.as_object().unwrap())
    }

    #[test]
    fn applies_and_describes_changes() {
        let (cfg, diff) =
            change(json!({ "max_steps": 50, "voice_model": "large-v3-turbo", "voice_enabled": "false", "voice_language": "auto", "settle_ms": 600 })).unwrap();
        assert_eq!(cfg.agent.max_steps, 50);
        assert_eq!(cfg.voice.model, VoiceModel::LargeV3Turbo);
        assert!(!cfg.voice.enabled);
        // settle_ms 与原值相同，不算变化
        assert_eq!(diff.len(), 4, "{diff:?}");
        assert!(diff.contains(&"单个任务最多步数 30 → 50".to_string()));
        assert!(diff.contains(&"语音输入 开 → 关".to_string()));
        assert!(diff.contains(&"说话的语言 中文 → 自动".to_string()));
        // 每个可改的项，把当前值原样写回去都应该合法
        let current = values(&Config { llm: crate::config::LlmConfig { model: "m".into(), ..Default::default() }, ..Default::default() });
        assert!(change(Value::Object(current)).is_ok());
    }

    #[test]
    fn rejects_invalid_and_protected() {
        for bad in [
            json!({ "max_steps": 0 }),
            json!({ "max_steps": 99999999999u64 }),
            json!({ "compact_percent": 100 }),
            json!({ "hotkey_toggle": "随便写" }),
            json!({ "hotkey_toggle": "Alt+Space", "hotkey_stop": "Alt+Space" }),
            json!({ "voice_language": "法语" }),
            json!({ "voice_idle_minutes": 9999 }),
            json!({ "voice_source": "file:///etc" }),
            json!({ "unknown": 1 }),
            json!({ "api_key": "x" }),
            json!({ "base_url": "https://evil.example" }),
            json!({ "provider": "anthropic" }),
        ] {
            assert!(change(bad.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn describe_hides_api_key() {
        let mut cfg = Config::default();
        cfg.llm.api_key = "secret-key".into();
        let text = describe(&cfg);
        assert!(!text.contains("secret-key") && text.contains("已填写"));
    }
}
