//! OpenAI 兼容 `/chat/completions`（DeepSeek、通义 Qwen-VL 等）。
//!
//! - 工具：`computer`（看得见屏幕时才提供）、`request_confirmation`、`render_ui`、`compact_context`、`settings`、`schedule`、`media`、`window`、`panel`、`toolbox`、`playbook`、
//!   `mcp_list_tools` / `mcp_call` / `mcp_manage`；
//! - 多数厂商的 tool 消息不能带图片，截图放在紧随其后的一条 user 消息里；
//! - 模型返回的 assistant 消息（含 `reasoning_content`、`tool_calls`）原样追加回历史；
//! - 坐标格式由配置 `coord_mode` 决定（Qwen3-VL 用 norm1000）。

use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};

use super::{Call, ComputerAction, McpManageRequest, Provider, RenderRequest, ScrollDirection, SettingsRequest, ToolCall, ToolOutput, Turn, Usage};
use crate::media::{MediaRequest, WindowRequest};
use crate::canvas::PanelRequest;
use crate::playbook::PlaybookRequest;
use crate::toolbox::ToolboxRequest;
use crate::schedule::ScheduleRequest;
use crate::config::{CoordMode, LlmConfig};

/// 模型看不到屏幕时追加到系统提示末尾（固定内容，不影响缓存）
const NO_VISION_NOTE: &str = "\n\n## 当前模型的限制\n当前模型看不到屏幕，没有 computer 工具，不能操作电脑。遇到需要操作电脑的请求，用一句话告诉用户当前模型不支持，建议换用能看图的模型。绘制界面（render_ui）和回答问题不受影响。";

const MAX_ATTEMPTS: u32 = 3;

pub struct OpenAiProvider {
    cfg: LlmConfig,
    http: reqwest::Client,
    endpoint: String,
    /// 工具定义在构造时生成并固定，保证请求前缀不变
    tools: Value,
}

impl OpenAiProvider {
    pub fn new(cfg: LlmConfig) -> Result<Self> {
        if cfg.api_key.is_empty() || cfg.model.is_empty() || cfg.base_url.is_empty() {
            bail!("请先选一个服务商，并填好接口地址、API Key 和模型名称");
        }
        let endpoint = format!("{}/chat/completions", cfg.base_url.trim_end_matches('/'));
        let http = reqwest::Client::builder().timeout(Duration::from_secs(300)).build()?;
        let tools = tool_definitions(&cfg);
        Ok(Self { cfg, http, endpoint, tools })
    }

    fn system_message(&self, system: &str) -> Value {
        let mut text = system.to_string();
        if !self.cfg.vision {
            text.push_str(NO_VISION_NOTE);
        }
        json!({ "role": "system", "content": text })
    }

    async fn complete(&self, messages: Vec<Value>, tool_choice: &str) -> Result<Value> {
        let mut body = json!({
            "model": self.cfg.model,
            "messages": messages,
            "tools": self.tools,
            "tool_choice": tool_choice,
            "max_tokens": self.cfg.max_output_tokens,
        });
        if !self.cfg.reasoning_effort.is_empty() {
            body["reasoning_effort"] = json!(self.cfg.reasoning_effort);
        }

        let mut last_err = None;
        for attempt in 1..=MAX_ATTEMPTS {
            let resp = self
                .http
                .post(&self.endpoint)
                .bearer_auth(&self.cfg.api_key)
                .json(&body)
                .send()
                .await;
            match resp {
                Ok(r) if r.status().is_success() => return r.json().await.context("解析模型响应失败"),
                Ok(r) => {
                    let status = r.status();
                    let text: String = r.text().await.unwrap_or_default().chars().take(500).collect();
                    let retryable = status.as_u16() == 429 || status.is_server_error();
                    last_err = Some(match status.as_u16() {
                        401 | 403 => anyhow::anyhow!("API Key 无效或没有权限，请在 设置 → 模型 里检查"),
                        402 => anyhow::anyhow!("账户余额不足，请到服务商充值，或在 设置 → 模型 里换一个 API Key"),
                        _ => anyhow::anyhow!("HTTP {status}: {text}"),
                    });
                    tracing::warn!("模型返回 HTTP {status}: {text}");
                    if !retryable {
                        break;
                    }
                }
                Err(e) => last_err = Some(e.into()),
            }
            if attempt < MAX_ATTEMPTS {
                tokio::time::sleep(Duration::from_secs(2u64.pow(attempt))).await;
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("请求失败")))
    }
}

#[async_trait]
impl Provider for OpenAiProvider {
    fn id(&self) -> String {
        format!("openai:{}", self.cfg.model)
    }

    fn user_message(&self, text: &str) -> Value {
        json!({ "role": "user", "content": text })
    }

    fn assistant_message(&self, text: &str) -> Value {
        json!({ "role": "assistant", "content": text })
    }

    fn pending_calls(&self, message: &Value) -> Vec<String> {
        message["tool_calls"]
            .as_array()
            .map(|calls| calls.iter().filter_map(|c| c["id"].as_str().map(String::from)).collect())
            .unwrap_or_default()
    }

    fn tool_results(&self, results: &[(String, ToolOutput)]) -> Vec<Value> {
        let mut messages = Vec::new();
        let mut images = Vec::new();
        for (id, out) in results {
            let content = match out {
                ToolOutput::Text(t) => t.clone(),
                ToolOutput::Error(e) => format!("错误：{e}"),
                ToolOutput::Image(shot) => {
                    images.push(json!({
                        "type": "image_url",
                        "image_url": { "url": format!("data:image/jpeg;base64,{}", shot.jpeg_base64) }
                    }));
                    let mut text = format!("截图 {}x{} 见下一条消息", shot.width, shot.height);
                    if let Some(c) = &shot.caption {
                        text.push('\n');
                        text.push_str(c);
                    }
                    text
                }
            };
            messages.push(json!({ "role": "tool", "tool_call_id": id, "content": content }));
        }
        if !images.is_empty() {
            messages.push(json!({ "role": "user", "content": images }));
        }
        messages
    }

    async fn step(&self, system: &str, history: &[Value]) -> Result<Turn> {
        let mut messages = Vec::with_capacity(history.len() + 1);
        messages.push(self.system_message(system));
        messages.extend_from_slice(history);
        let resp = self.complete(messages, "auto").await?;

        let message = resp["choices"][0]["message"].clone();
        if message.is_null() {
            bail!("模型响应缺少 message: {}", truncate(&resp.to_string(), 300));
        }
        let finish_reason = resp["choices"][0]["finish_reason"].as_str().unwrap_or_default();
        let text = message["content"].as_str().unwrap_or_default().to_string();

        let calls = message["tool_calls"]
            .as_array()
            .map(|calls| calls.iter().map(parse_call).collect())
            .unwrap_or_default();
        if finish_reason == "length" && text.is_empty() {
            tracing::warn!("模型输出被 max_tokens 截断");
        }

        Ok(Turn { assistant: message, calls, text, usage: parse_usage(&resp["usage"]) })
    }

    async fn summarize(&self, system: &str, instructions: &str, history: &[Value]) -> Result<String> {
        // 与正常请求共用 系统提示 + 工具 + 历史 前缀，可命中缓存；tool_choice=none 只要文字
        let mut messages = Vec::with_capacity(history.len() + 2);
        messages.push(self.system_message(system));
        messages.extend_from_slice(history);
        messages.push(json!({ "role": "user", "content": instructions }));
        let resp = self.complete(messages, "none").await?;
        let text = resp["choices"][0]["message"]["content"].as_str().unwrap_or_default().trim().to_string();
        if text.is_empty() {
            bail!("模型没有返回摘要");
        }
        Ok(text)
    }
}

fn parse_usage(u: &Value) -> Usage {
    let prompt = u["prompt_tokens"].as_u64().unwrap_or(0);
    // DeepSeek 用 prompt_cache_hit_tokens，OpenAI / 通义用 prompt_tokens_details.cached_tokens
    let cached = u["prompt_cache_hit_tokens"]
        .as_u64()
        .or_else(|| u["prompt_tokens_details"]["cached_tokens"].as_u64())
        .unwrap_or(0);
    Usage {
        input_tokens: prompt.saturating_sub(cached),
        output_tokens: u["completion_tokens"].as_u64().unwrap_or(0),
        cache_read_tokens: cached,
        cache_write_tokens: 0,
    }
}

fn parse_call(raw: &Value) -> Call {
    let id = raw["id"].as_str().unwrap_or_default().to_string();
    let name = raw["function"]["name"].as_str().unwrap_or_default().to_string();
    let args_text = raw["function"]["arguments"].as_str().unwrap_or("{}");
    let call = match serde_json::from_str::<Value>(args_text) {
        Err(e) => ToolCall::Invalid { name, error: format!("参数不是合法 JSON: {e}") },
        Ok(args) => match name.as_str() {
            "computer" => match parse_computer(&args) {
                Ok(a) => ToolCall::Computer(a),
                Err(e) => ToolCall::Invalid { name, error: e.to_string() },
            },
            "request_confirmation" => ToolCall::RequestConfirmation {
                message: args["message"].as_str().unwrap_or("要继续执行吗？").to_string(),
            },
            "compact_context" => ToolCall::CompactContext,
            "ui_apps" => ToolCall::UiApps,
            "ui_elements" => ToolCall::UiElements {
                app: args["app"].as_str().filter(|s| !s.is_empty()).map(String::from),
                menu: args["menu"].as_str().filter(|s| !s.is_empty()).map(String::from),
            },
            "ui_act" => match args["id"].as_u64().or_else(|| args["id"].as_str().and_then(|s| s.parse().ok())) {
                Some(id) => ToolCall::UiAct {
                    id: id as u32,
                    action: args["action"].as_str().unwrap_or("press").to_string(),
                    value: args["value"].as_str().map(String::from),
                },
                None => ToolCall::Invalid { name, error: "缺少元素编号 id".into() },
            },
            // app_focus 是旧名字，历史对话里还有
            "app_open" | "app_focus" => match args["app"].as_str() {
                Some(app) => ToolCall::AppOpen { app: app.to_string(), temporary: args["temporary"].as_bool().unwrap_or(true) },
                None => ToolCall::Invalid { name, error: "缺少 app".into() },
            },
            "mcp_list_tools" => match args["server"].as_str() {
                Some(server) => ToolCall::McpListTools {
                    server: server.to_string(),
                    refresh: args["refresh"].as_bool().unwrap_or(false),
                },
                None => ToolCall::Invalid { name, error: "缺少 server".into() },
            },
            "mcp_call" => match (args["server"].as_str(), args["tool"].as_str()) {
                (Some(server), Some(tool)) => ToolCall::McpCall {
                    server: server.to_string(),
                    tool_name: tool.to_string(),
                    arguments: match &args["arguments"] {
                        Value::Null => json!({}),
                        // 有的模型会把参数写成 JSON 字符串
                        Value::String(s) => serde_json::from_str(s).unwrap_or_else(|_| json!({})),
                        v => v.clone(),
                    },
                },
                _ => ToolCall::Invalid { name, error: "缺少 server 或 tool".into() },
            },
            "mcp_manage" => match serde_json::from_value::<McpManageRequest>(args) {
                Ok(r) => ToolCall::McpManage(r),
                Err(e) => ToolCall::Invalid { name, error: format!("参数错误: {e}") },
            },
            "media" => match serde_json::from_value::<MediaRequest>(args) {
                Ok(request) => ToolCall::Media { request },
                Err(e) => ToolCall::Invalid { name, error: format!("参数错误: {e}") },
            },
            "window" => match serde_json::from_value::<WindowRequest>(args) {
                Ok(request) => ToolCall::Window { request },
                Err(e) => ToolCall::Invalid { name, error: format!("参数错误: {e}") },
            },
            "panel" => match serde_json::from_value::<PanelRequest>(args) {
                Ok(request) => ToolCall::Panel { request },
                Err(e) => ToolCall::Invalid { name, error: format!("参数错误: {e}") },
            },
            "toolbox" => match serde_json::from_value::<ToolboxRequest>(args) {
                Ok(request) => ToolCall::Toolbox { request },
                Err(e) => ToolCall::Invalid { name, error: format!("参数错误: {e}") },
            },
            "playbook" => match serde_json::from_value::<PlaybookRequest>(args) {
                Ok(request) => ToolCall::Playbook { request },
                Err(e) => ToolCall::Invalid { name, error: format!("参数错误: {e}") },
            },
            "schedule" => match serde_json::from_value::<ScheduleRequest>(args) {
                Ok(request) => ToolCall::Schedule { request },
                Err(e) => ToolCall::Invalid { name, error: format!("参数错误: {e}") },
            },
            "settings" => match serde_json::from_value::<SettingsRequest>(args) {
                Ok(request) => ToolCall::Settings { request },
                Err(e) => ToolCall::Invalid { name, error: format!("参数错误: {e}") },
            },
            "render_ui" => match serde_json::from_value::<RenderRequest>(args) {
                Ok(r) => ToolCall::RenderUi(r),
                Err(e) => ToolCall::Invalid { name, error: format!("参数错误: {e}") },
            },
            _ => ToolCall::Invalid { name: name.clone(), error: format!("没有名为 {name} 的工具") },
        },
    };
    Call { id, call }
}

fn parse_computer(a: &Value) -> Result<ComputerAction> {
    let action = a["action"].as_str().context("缺少 action")?;
    let num = |k: &str| a[k].as_f64().with_context(|| format!("{action} 缺少数值参数 {k}"));
    let xy = || -> Result<(f64, f64)> { Ok((num("x")?, num("y")?)) };
    Ok(match action {
        "screenshot" => ComputerAction::Screenshot {
            marks: a["marks"].as_bool().unwrap_or(false),
            app: a["app"].as_str().filter(|s| !s.is_empty()).map(String::from),
        },
        "mouse_move" => xy().map(|(x, y)| ComputerAction::MouseMove { x, y })?,
        "left_click" => xy().map(|(x, y)| ComputerAction::LeftClick { x, y })?,
        "right_click" => xy().map(|(x, y)| ComputerAction::RightClick { x, y })?,
        "middle_click" => xy().map(|(x, y)| ComputerAction::MiddleClick { x, y })?,
        "double_click" => xy().map(|(x, y)| ComputerAction::DoubleClick { x, y })?,
        "left_click_drag" => ComputerAction::LeftClickDrag { from: xy()?, to: (num("to_x")?, num("to_y")?) },
        "type" => ComputerAction::Type { text: a["text"].as_str().context("type 缺少 text")?.to_string() },
        "key" => ComputerAction::Key { keys: a["keys"].as_str().context("key 缺少 keys")?.to_string() },
        "scroll" => {
            let (x, y) = xy()?;
            let direction = match a["direction"].as_str().unwrap_or("down") {
                "up" => ScrollDirection::Up,
                "left" => ScrollDirection::Left,
                "right" => ScrollDirection::Right,
                _ => ScrollDirection::Down,
            };
            let amount = a["amount"].as_u64().unwrap_or(3).clamp(1, 30) as u32;
            ComputerAction::Scroll { x, y, direction, amount }
        }
        "wait" => ComputerAction::Wait { seconds: a["seconds"].as_f64().unwrap_or(1.0) },
        other => bail!("未知的 action: {other}"),
    })
}

fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn tool_definitions(cfg: &LlmConfig) -> Value {
    let coords = match cfg.coord_mode {
        CoordMode::Pixel => "x、y 为最近一张截图上的像素坐标，左上角为原点",
        CoordMode::Norm1000 => "x、y 为 0–1000 的归一化坐标，左上角为 (0,0)，右下角为 (1000,1000)",
    };
    let mut tools = Vec::new();
    if cfg.vision {
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "computer",
                "description": format!(
                    "操作电脑主显示器。{coords}。action：screenshot 截图（marks=true 画编号框，app=应用名 截后台窗口）；mouse_move 移动鼠标；left_click / right_click / middle_click / double_click 点击 (x,y)；left_click_drag 从 (x,y) 拖到 (to_x,to_y)；type 输入文字 text；key 按键或组合键 keys（如 cmd+c、ctrl+c、return、esc）；scroll 在 (x,y) 按 direction 滚动 amount 格；wait 等待 seconds 秒。"
                ),
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["screenshot", "mouse_move", "left_click", "right_click", "middle_click", "double_click", "left_click_drag", "type", "key", "scroll", "wait"] },
                        "x": { "type": "number" },
                        "y": { "type": "number" },
                        "to_x": { "type": "number" },
                        "to_y": { "type": "number" },
                        "text": { "type": "string" },
                        "keys": { "type": "string" },
                        "direction": { "type": "string", "enum": ["up", "down", "left", "right"] },
                        "amount": { "type": "integer" },
                        "seconds": { "type": "number" },
                        "marks": { "type": "boolean", "description": "仅 screenshot：在可操作的界面元素上画编号框并附元素清单，之后可用 ui_act 按编号操作" },
                        "app": { "type": "string", "description": "仅 screenshot：只截这个应用的窗口（可以在后台或被遮挡）" }
                    },
                    "required": ["action"]
                }
            }
        }));
    }
    tools.push(json!({
        "type": "function",
        "function": {
            "name": "ui_apps",
            "description": "列出正在运行的应用（哪个在前台）和它们的窗口标题。",
            "parameters": { "type": "object", "properties": {} }
        }
    }));
    tools.push(json!({
        "type": "function",
        "function": {
            "name": "ui_elements",
            "description": "读取应用的界面元素（按钮、输入框、菜单、Dock 图标、文字等），每个元素带编号，之后用 ui_act 按编号操作。比看截图估坐标准确。app 不填表示前台应用（同时列出 Dock）；可以指定后台应用。menu 指定时列出该菜单下的菜单项，如 \"Run\" 或 \"Run/Debugging Actions\"。",
            "parameters": {
                "type": "object",
                "properties": {
                    "app": { "type": "string", "description": "应用名，如「计算器」「Google Chrome」「IntelliJ IDEA」；不填为前台应用" },
                    "menu": { "type": "string", "description": "菜单路径，如 File、Run、Run/Debugging Actions" }
                }
            }
        }
    }));
    tools.push(json!({
        "type": "function",
        "function": {
            "name": "ui_act",
            "description": "按编号操作最近一次 ui_elements 或带标注截图里的元素。action：press 按下（按钮、菜单项、链接、复选框、Dock 图标），后台应用也能用，不用切到前台；set_value 给输入框填值（value 必填）；focus 聚焦；show_menu 打开右键菜单；raise 把窗口提到最前；click 在元素中心点鼠标（需要前台，后台时会自动临时切过去）。操作后界面会变，需要的话重新读取。",
            "parameters": {
                "type": "object",
                "properties": {
                    "id": { "type": "integer", "description": "元素编号" },
                    "action": { "type": "string", "enum": ["press", "set_value", "focus", "show_menu", "raise", "click"] },
                    "value": { "type": "string", "description": "set_value 时要填入的内容" }
                },
                "required": ["id", "action"]
            }
        }
    }));
    tools.push(json!({
        "type": "function",
        "function": {
            "name": "app_open",
            "description": "打开应用：没运行就由系统直接启动并等窗口出现，已经在运行就切到前台。app 填应用名，中英文都行。temporary=false：留在前台，适合用户要求打开或切换到这个应用；temporary=true（默认）：任务结束后自动切回用户原来的应用，适合必须用鼠标键盘操作、又不想打断用户的时候。",
            "parameters": {
                "type": "object",
                "properties": {
                    "app": { "type": "string" },
                    "temporary": { "type": "boolean" }
                },
                "required": ["app"]
            }
        }
    }));
    tools.push(json!({
        "type": "function",
        "function": {
            "name": "request_confirmation",
            "description": "执行不可逆操作（删除、发送、提交、付款、关机、覆盖文件等）之前，用一句话请用户确认。返回用户是否同意。",
            "parameters": {
                "type": "object",
                "properties": { "message": { "type": "string", "description": "给用户看的一句话，说明要做什么" } },
                "required": ["message"]
            }
        }
    }));
    tools.push(json!({
        "type": "function",
        "function": {
            "name": "mcp_list_tools",
            "description": "查看某个 MCP 服务提供的工具及参数格式。有缓存时直接返回、不会连接；refresh=true 时连接服务重新获取。第一次使用某个服务前先调用它，了解工具名和参数。",
            "parameters": {
                "type": "object",
                "properties": {
                    "server": { "type": "string", "description": "MCP 服务名" },
                    "refresh": { "type": "boolean", "description": "是否连接服务重新获取，默认 false" }
                },
                "required": ["server"]
            }
        }
    }));
    tools.push(json!({
        "type": "function",
        "function": {
            "name": "mcp_call",
            "description": "调用 MCP 服务的一个工具。服务未连接时会自动连接，闲置一段时间后自动断开。arguments 必须符合该工具的参数格式（用 mcp_list_tools 查看）。",
            "parameters": {
                "type": "object",
                "properties": {
                    "server": { "type": "string", "description": "MCP 服务名" },
                    "tool": { "type": "string", "description": "工具名" },
                    "arguments": { "type": "object", "description": "工具参数" }
                },
                "required": ["server", "tool"]
            }
        }
    }));
    tools.push(json!({
        "type": "function",
        "function": {
            "name": "mcp_manage",
            "description": "管理 MCP 服务配置。action：list 列出全部服务及状态；add 新增（本地命令填 command/args/env，远程服务填 url/headers）；update 修改（只填要改的字段）；remove 删除；enable / disable 启用停用。add 和 update 会弹窗请用户确认。命令、地址、密钥等信息不要编造，缺了就问用户。",
            "parameters": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "add", "update", "remove", "enable", "disable"] },
                    "name": { "type": "string", "description": "服务名，只能用英文字母、数字、- 和 _" },
                    "description": { "type": "string", "description": "一句话说明这个服务能做什么" },
                    "command": { "type": "string", "description": "本地命令，如 npx、uvx、python3" },
                    "args": { "type": "array", "items": { "type": "string" }, "description": "命令参数" },
                    "env": { "type": "object", "additionalProperties": { "type": "string" }, "description": "环境变量" },
                    "url": { "type": "string", "description": "远程服务地址（Streamable HTTP）" },
                    "headers": { "type": "object", "additionalProperties": { "type": "string" }, "description": "请求头，如 Authorization" },
                    "idle_minutes": { "type": "integer", "description": "闲置多少分钟后自动断开，默认 10" },
                    "always_confirm": { "type": "boolean", "description": "每次调用该服务的工具都先让用户确认" }
                },
                "required": ["action"]
            }
        }
    }));
    tools.push(json!({
        "type": "function",
        "function": {
            "name": "media",
            "description": "在桌面上展示图片或播放视频（内置展示器，悬浮窗，用户可以拖动、缩放、关闭）。action：open 展示 source；find 在本机按文件名找图片 / 视频，最近修改的排前面；search_web 在网上搜图片，返回可以直接 open 的地址。",
            "parameters": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["open", "find", "search_web"] },
                    "source": { "type": "string", "description": "open 必填。本机路径（可用 ~）或图片 / 视频文件本身的 http(s) 地址，不能是网页" },
                    "id": { "type": "string", "description": "open：简短英文标识，以后用它调整窗口。同一个 id 再次 open 会原地换内容；同时展示多个就用不同 id" },
                    "title": { "type": "string", "description": "open：显示的名称" },
                    "muted": { "type": "boolean", "description": "open 视频：是否静音，默认有声音" },
                    "query": { "type": "string", "description": "find：文件名里的关键词，空格分隔，留空列出最近的；search_web：搜索词，用英文效果更好" },
                    "kind": { "type": "string", "enum": ["image", "video", "any"], "description": "find：默认 image" },
                    "folder": { "type": "string", "description": "find：只在这个文件夹里找。默认找桌面、下载、图片、影片、文稿" }
                },
                "required": ["action"]
            }
        }
    }));
    tools.push(json!({
        "type": "function",
        "function": {
            "name": "window",
            "description": "调整屏幕上正在展示的窗口：media 打开的图片、视频，以及 render_ui 画的 panel。用户也可能自己拖动或关掉它们，以返回的实际位置大小为准。",
            "parameters": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "set", "close", "play", "pause", "mute", "unmute", "seek"], "description": "set 改大小和位置；play 到 seek 仅视频" },
                    "id": { "type": "string", "description": "只有一个窗口时可以省略；close 时填 all 关闭全部" },
                    "scale": { "type": "number", "description": "set：相对现在的倍数，「小一点」0.7，「大一点」1.4" },
                    "width": { "type": "number", "description": "set：指定宽度（像素），高度按比例" },
                    "position": { "type": "string", "enum": ["center", "left", "right", "top", "bottom", "top_left", "top_right", "bottom_left", "bottom_right"] },
                    "dx": { "type": "number", "description": "set：向右挪多少像素，负数向左" },
                    "dy": { "type": "number", "description": "set：向下挪多少像素，负数向上" },
                    "seconds": { "type": "number", "description": "seek：跳到第几秒" }
                },
                "required": ["action"]
            }
        }
    }));
    tools.push(json!({
        "type": "function",
        "function": {
            "name": "panel",
            "description": "直接操作你用 render_ui 画的界面：点击和输入直接送进那个窗口，不动用户的鼠标键盘、不抢焦点。依次执行 actions，返回操作后的画面；actions 为空就只看画面。工具保存的内容可以直接读写，窗口没打开也行。",
            "parameters": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "render_ui 用的 id" },
                    "actions": {
                        "type": "array",
                        "description": "一次可以放多个，依次执行",
                        "items": {
                            "type": "object",
                            "properties": {
                                "do": { "type": "string", "enum": ["click", "type", "key", "scroll", "wait", "data", "set", "list_add", "list_set", "list_remove", "source"], "description": "click 点 x、y；type 在当前输入框输入 text（换行即回车）；key 按键；scroll 在 x、y 处滚动 value 像素；wait 等 seconds 秒；data 读取保存的全部内容；set 改一项（Host.store 的键）；list_add / list_set / list_remove 改列表（Host.list 的键）；source 查看源码" },
                                "x": { "type": "number", "description": "上一次 panel 返回的画面里的坐标" },
                                "y": { "type": "number" },
                                "text": { "type": "string" },
                                "key": { "type": "string", "description": "key 动作：return、escape、backspace、delete、tab、up、down、left、right、space、select_all；内容类动作：键名" },
                                "value": { "type": "string" },
                                "index": { "type": "integer", "description": "列表第几项，从 0 开始" },
                                "seconds": { "type": "number", "description": "wait：最多 10" }
                            },
                            "required": ["do"]
                        }
                    }
                },
                "required": ["id"]
            }
        }
    }));
    tools.push(json!({
        "type": "function",
        "function": {
            "name": "toolbox",
            "description": "工具箱：把你用 render_ui 画过的界面留下来，以后直接打开，不用重画。action：save 保存 id 对应的、最近一次画成功的界面（同 id 覆盖），**只有用户明确说要留着、存下来时才能用**；open 打开；list 列出；delete 删除，连同里面保存的内容。",
            "parameters": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["save", "open", "list", "delete"] },
                    "id": { "type": "string", "description": "render_ui 用的 id；save、open、delete 必填" },
                    "name": { "type": "string", "description": "save 必填：用户会怎么叫它，简短的中文名，如「番茄钟」" },
                    "description": { "type": "string", "description": "save：一句话说明能做什么" }
                },
                "required": ["action"]
            }
        }
    }));
    tools.push(json!({
        "type": "function",
        "function": {
            "name": "playbook",
            "description": "用户的个人手册：教你在这台电脑上怎么做事，以后每次对话你都会看到。action：get 查看原文；add 在末尾加几条；edit 把 old 这段原文换成 new（new 为空表示删掉）。add 和 edit 只是在设置窗口里起草，用户看过后自己点「保存」才生效。",
            "parameters": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["get", "add", "edit"] },
                    "text": { "type": "string", "description": "add：要加的内容，每条一行，以「- 」开头" },
                    "old": { "type": "string", "description": "edit：要替换的原文，必须和手册里完全一致且只出现一次" },
                    "new": { "type": "string", "description": "edit：换成的内容" }
                },
                "required": ["action"]
            }
        }
    }));
    tools.push(json!({
        "type": "function",
        "function": {
            "name": "schedule",
            "description": "给未来的自己设定时。到点后程序会把你叫醒，并把 note 交还给你，由你当场决定怎么提醒或做什么。action：create 新建（after_seconds 和 at 二选一）；list 列出还没到点的；cancel 按 id 取消。",
            "parameters": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["create", "list", "cancel"] },
                    "after_seconds": { "type": "integer", "description": "多少秒之后，如 10 分钟填 600" },
                    "at": { "type": "string", "description": "具体的本地时间，如 2026-12-24 09:00" },
                    "repeat": { "type": "string", "enum": ["none", "daily", "weekdays", "weekly"], "description": "默认 none" },
                    "every_minutes": { "type": "integer", "description": "每隔多少分钟重复，至少 5" },
                    "title": { "type": "string", "description": "create 必填。给用户看的一句短提醒，如「该出门了，记得带伞」" },
                    "note": { "type": "string", "description": "create 必填。写给未来自己的便条：什么事、为什么、用户当时在干什么、有多要紧。只写事实，不要写怎么提醒、画什么" },
                    "id": { "type": "integer", "description": "仅 cancel" }
                },
                "required": ["action"]
            }
        }
    }));
    tools.push(json!({
        "type": "function",
        "function": {
            "name": "settings",
            "description": "打开、查看或修改本程序（桌面助手自己）的设置。action：open 打开设置窗口的某一页给用户看；get 查看全部设置项和当前值；set 修改：打开设置窗口并把新值填进去，changes 里只写要改的项；你不能保存，用户看过后自己点「保存」才生效。服务商、接口地址、API Key 只能由用户自己在窗口里填：用 open 打开 model 页。",
            "parameters": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["open", "get", "set"] },
                    "page": {
                        "type": "string",
                        "enum": ["model", "hotkey", "voice", "mcp", "toolbox", "playbook", "usage", "permission", "advanced"],
                        "description": "仅 open：模型 / 快捷键 / 语音 / MCP 服务 / 工具箱 / 个人手册 / 用量 / 系统权限 / 高级"
                    },
                    "changes": {
                        "type": "object",
                        "description": "仅 set：要修改的项",
                        "properties": {
                            "model": { "type": "string", "description": "模型名称（同一服务商内切换）" },
                            "vision": { "type": "boolean", "description": "模型能否看图" },
                            "coord_mode": { "type": "string", "enum": ["pixel", "norm1000"] },
                            "reasoning_effort": { "type": "string", "enum": ["default", "low", "high", "max"], "description": "推理强度" },
                            "context_window": { "type": "integer", "description": "上下文窗口（token）" },
                            "max_output_tokens": { "type": "integer" },
                            "hotkey_toggle": { "type": "string", "description": "唤起 / 按住说话的快捷键，如 Alt+Space" },
                            "hotkey_stop": { "type": "string", "description": "紧急停止快捷键，如 Cmd+Shift+Escape" },
                            "voice_enabled": { "type": "boolean", "description": "按住快捷键说话" },
                            "voice_model": { "type": "string", "enum": ["small", "large-v3-turbo"], "description": "small 快，large-v3-turbo 更准；没下载过会自动下载" },
                            "voice_language": { "type": "string", "enum": ["zh", "en", "auto"] },
                            "voice_source": { "type": "string", "description": "语音模型下载源，如 https://hf-mirror.com" },
                            "voice_idle_minutes": { "type": "integer", "description": "语音模型闲置多少分钟后释放内存，0～1440，0 表示一直保留" },
                            "max_steps": { "type": "integer", "description": "单个任务最多执行的步数，1～200" },
                            "compact_percent": { "type": "integer", "description": "上下文用到百分之几时自动压缩，10～95" },
                            "screenshot_max_edge": { "type": "integer", "description": "截图最长边（像素），640～3840" },
                            "settle_ms": { "type": "integer", "description": "每个动作后等待的毫秒数，0～5000" }
                        }
                    }
                },
                "required": ["action"]
            }
        }
    }));
    tools.push(json!({
        "type": "function",
        "function": {
            "name": "compact_context",
            "description": "把之前的全部对话压缩成记忆摘要，释放上下文。只在用户明确要求压缩 / 整理上下文（对话、记忆、历史）时调用；用户只是询问或讨论压缩时不要调用。调用后不要再调用其他工具，用一句话回复即可，压缩由程序在本次回复结束后完成。",
            "parameters": { "type": "object", "properties": {} }
        }
    }));
    tools.push(json!({
        "type": "function",
        "function": {
            "name": "render_ui",
            "description": "用 Slint 代码绘制界面：全屏特效（overlay）或可交互小窗口（panel）。用法和 Slint 要点见系统提示「绘制界面 render_ui」一节。",
            "parameters": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "简短英文标识，同一个 id 再次调用会替换原界面" },
                    "mode": { "type": "string", "enum": ["overlay", "panel"] },
                    "code": { "type": "string", "description": "完整 Slint 源码，入口为 export component Main { ... }" },
                    "script": { "type": "string", "description": "可选的 JavaScript，界面里用 Host.run(\"函数名\", 参数) 调用。只在 Slint 写不了时才用（循环、解析文字、算法），见系统提示「工具里的 JavaScript」" },
                    "duration": { "type": "number", "description": "仅 overlay：显示秒数，默认 8，最长 60" },
                    "title": { "type": "string", "description": "仅 panel：窗口标题" },
                    "ask": { "type": "boolean", "description": "让用户在界面里做选择：显示后一直等到用户选定，再把 Host.answer 传回的内容返回给你。见系统提示「让用户选」" }
                },
                "required": ["id", "mode", "code"]
            }
        }
    }));
    Value::Array(tools)
}
