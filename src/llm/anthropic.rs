//! Anthropic Messages API（Claude Sonnet 5.5 / Opus 5.5）。
//!
//! 接入阶段要点（需求 §4、§6）：
//! - 电脑操作使用 `computer_toolset_20260801`（无 name、无屏幕尺寸参数），
//!   每个 tool_result 需回传 `"toolset_name": "computer"`；
//! - `request_confirmation` 作为自定义工具声明；
//! - 系统提示末尾放一个 `cache_control` 断点 + 顶层自动缓存；
//! - 模型返回的 content（含 thinking 块）原样追加回历史。

use anyhow::{Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};

use super::{Provider, ToolOutput, Turn};
use crate::config::LlmConfig;

pub struct AnthropicProvider {
    cfg: LlmConfig,
    #[allow(dead_code)]
    http: reqwest::Client,
}

impl AnthropicProvider {
    pub fn new(cfg: LlmConfig) -> Result<Self> {
        if cfg.api_key.is_empty() || cfg.model.is_empty() {
            bail!("Anthropic 需要在配置中填写 api_key 和 model");
        }
        Ok(Self { cfg, http: reqwest::Client::new() })
    }
}

#[async_trait]
impl Provider for AnthropicProvider {
    fn id(&self) -> String {
        format!("anthropic:{}", self.cfg.model)
    }

    fn user_message(&self, text: &str) -> Value {
        json!({ "role": "user", "content": [{ "type": "text", "text": text }] })
    }

    fn assistant_message(&self, text: &str) -> Value {
        json!({ "role": "assistant", "content": [{ "type": "text", "text": text }] })
    }

    fn pending_calls(&self, message: &Value) -> Vec<String> {
        message["content"]
            .as_array()
            .map(|blocks| {
                blocks
                    .iter()
                    .filter(|b| b["type"] == "tool_use")
                    .filter_map(|b| b["id"].as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn tool_results(&self, results: &[(String, ToolOutput)]) -> Vec<Value> {
        // TODO(接入)：computer 工具的结果需带 "toolset_name": "computer"；request_confirmation 不带。
        let blocks: Vec<Value> = results
            .iter()
            .map(|(id, out)| match out {
                ToolOutput::Text(t) => json!({ "type": "tool_result", "tool_use_id": id, "content": t }),
                ToolOutput::Error(e) => {
                    json!({ "type": "tool_result", "tool_use_id": id, "content": e, "is_error": true })
                }
                ToolOutput::Image(shot) => {
                    let mut content = vec![json!({
                        "type": "image",
                        "source": { "type": "base64", "media_type": "image/jpeg", "data": shot.jpeg_base64 }
                    })];
                    if let Some(c) = &shot.caption {
                        content.push(json!({ "type": "text", "text": c }));
                    }
                    json!({ "type": "tool_result", "tool_use_id": id, "content": content })
                }
            })
            .collect();
        vec![json!({ "role": "user", "content": blocks })]
    }

    async fn step(&self, _system: &str, _history: &[Value]) -> Result<Turn> {
        bail!("Claude 接入尚未实现（下一阶段完成）")
    }

    async fn summarize(&self, _system: &str, _instructions: &str, _history: &[Value]) -> Result<String> {
        bail!("Claude 接入尚未实现（下一阶段完成）")
    }
}
