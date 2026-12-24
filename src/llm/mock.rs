//! 模拟 provider：不调用任何模型，用固定剧本跑通「截图 → 确认 → 结果」整条链路。
//!
//! 剧本：指令含「删除」时先请求确认；含「烟花」「天气」时绘制示例界面，否则截一张图；
//! 最后返回一句话结果。

use anyhow::Result;
use async_trait::async_trait;
use serde_json::{Value, json};

use super::{Call, ComputerAction, Provider, RenderRequest, ToolCall, ToolOutput, Turn, UiMode, Usage};

pub struct MockProvider;

impl MockProvider {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Provider for MockProvider {
    fn id(&self) -> String {
        "mock".into()
    }

    fn user_message(&self, text: &str) -> Value {
        json!({ "role": "user", "content": text })
    }

    fn assistant_message(&self, text: &str) -> Value {
        json!({ "role": "assistant", "content": text, "calls": [] })
    }

    fn pending_calls(&self, message: &Value) -> Vec<String> {
        message["calls"].as_array().map(|a| a.iter().filter_map(|c| c["id"].as_str().map(String::from)).collect()).unwrap_or_default()
    }

    fn tool_results(&self, results: &[(String, ToolOutput)]) -> Vec<Value> {
        results
            .iter()
            .map(|(id, out)| match out {
                ToolOutput::Text(t) => json!({ "role": "tool", "id": id, "content": t }),
                ToolOutput::Error(e) => json!({ "role": "tool", "id": id, "error": e }),
                ToolOutput::Image(shot) => json!({
                    "role": "tool", "id": id,
                    "content": format!("screenshot {}x{}", shot.width, shot.height),
                    "image": shot.jpeg_base64,
                }),
            })
            .collect()
    }

    async fn step(&self, _system: &str, history: &[Value]) -> Result<Turn> {
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;

        // 当前任务 = 最后一条 user 消息之后的内容
        let start = history
            .iter()
            .rposition(|m| m["role"] == "user")
            .unwrap_or(0);
        let instruction = history
            .get(start)
            .and_then(|m| m["content"].as_str())
            .unwrap_or_default()
            .to_string();
        let since = &history[start..];
        let confirmed = since.iter().any(|m| m["role"] == "tool" && m["id"] == "confirm");
        let shot = since
            .iter()
            .find(|m| m["role"] == "tool" && m["id"] == "shot")
            .and_then(|m| m["content"].as_str())
            .map(str::to_string);

        let rendered = since.iter().find(|m| m["role"] == "tool" && m["id"] == "render").cloned();
        let render = if instruction.contains("烟花") {
            Some(RenderRequest {
                id: "fireworks".into(),
                mode: UiMode::Overlay,
                code: include_str!("../../examples/fireworks.slint").into(),
                script: None,
                duration: Some(8.0),
                title: None,
                ask: false,
            })
        } else if instruction.contains("天气") {
            Some(RenderRequest {
                id: "weather".into(),
                mode: UiMode::Panel,
                code: include_str!("../../examples/weather.slint").into(),
                script: None,
                duration: None,
                title: Some("北京天气".into()),
                ask: false,
            })
        } else {
            None
        };

        // 模拟模型对「压缩上下文」的理解：明确要求时调用 compact_context，询问时不调用
        let last_line = instruction.lines().last().unwrap_or_default();
        let wants_compact = last_line.contains("压缩上下文") && !last_line.contains("什么");
        let compact_called = since.iter().any(|m| m["role"] == "tool" && m["id"] == "compact");

        let (calls, text) = if wants_compact && !compact_called {
            (vec![Call { id: "compact".into(), call: ToolCall::CompactContext }], String::new())
        } else if wants_compact {
            (vec![], "（模拟）好的，马上压缩".to_string())
        } else if instruction.contains("删除") && !confirmed {
            let call = Call {
                id: "confirm".into(),
                call: ToolCall::RequestConfirmation { message: "（模拟）确定要删除吗？".into() },
            };
            (vec![call], String::new())
        } else if let (Some(req), None) = (render, &rendered) {
            (vec![Call { id: "render".into(), call: ToolCall::RenderUi(req) }], String::new())
        } else if let Some(r) = rendered {
            let detail = r["content"].as_str().or(r["error"].as_str()).unwrap_or_default().to_string();
            (vec![], format!("（模拟）{detail}"))
        } else if shot.is_none() {
            let call = Call { id: "shot".into(), call: ToolCall::Computer(ComputerAction::Screenshot { marks: false, app: None }) };
            (vec![call], String::new())
        } else {
            let last_line = instruction.lines().last().unwrap_or_default();
            (vec![], format!("（模拟）已收到「{last_line}」，{}", shot.unwrap_or_default()))
        };

        let assistant = json!({
            "role": "assistant",
            "content": text,
            "calls": calls.iter().map(|c| json!({ "id": c.id, "call": c.call })).collect::<Vec<_>>(),
        });
        Ok(Turn { assistant, calls, text, usage: Usage::default() })
    }

    async fn summarize(&self, _system: &str, _instructions: &str, history: &[Value]) -> Result<String> {
        Ok(format!("（模拟摘要）此前共有 {} 条消息。", history.len()))
    }
}
