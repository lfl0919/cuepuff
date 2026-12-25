//! 大模型接入层。每个 provider 用自己的原生消息格式（`serde_json::Value`）维护历史，
//! Agent 只追加、不修改，以保证前缀缓存命中和 Claude thinking 块的有效性（需求 §6.2）。

mod anthropic;
mod mock;
mod openai;

use std::ops::AddAssign;

use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::computer::Screenshot;
use crate::media::{MediaRequest, WindowRequest};
use crate::canvas::PanelRequest;
use crate::playbook::PlaybookRequest;
use crate::toolbox::ToolboxRequest;
use crate::schedule::ScheduleRequest;
use crate::config::{LlmConfig, ProviderKind};

/// 一次调用的 token 用量
#[derive(Debug, Clone, Copy, Default)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
}

impl AddAssign for Usage {
    fn add_assign(&mut self, rhs: Self) {
        self.input_tokens += rhs.input_tokens;
        self.output_tokens += rhs.output_tokens;
        self.cache_read_tokens += rhs.cache_read_tokens;
        self.cache_write_tokens += rhs.cache_write_tokens;
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ScrollDirection {
    Up,
    Down,
    Left,
    Right,
}

/// 模型请求的电脑操作。坐标是模型坐标空间（像素或 0–1000），由 Agent 负责换算。
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ComputerAction {
    /// 截图。marks：在可操作的界面元素上画编号框并附元素清单；app：截取该应用的窗口（可在后台、被遮挡）
    Screenshot {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        marks: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        app: Option<String>,
    },
    MouseMove { x: f64, y: f64 },
    LeftClick { x: f64, y: f64 },
    RightClick { x: f64, y: f64 },
    MiddleClick { x: f64, y: f64 },
    DoubleClick { x: f64, y: f64 },
    LeftClickDrag { from: (f64, f64), to: (f64, f64) },
    /// 输入文本
    Type { text: String },
    /// 按键或组合键，如 `cmd+space`、`ctrl+c`、`Return`
    Key { keys: String },
    Scroll { x: f64, y: f64, direction: ScrollDirection, amount: u32 },
    Wait { seconds: f64 },
}

/// 界面显示方式（需求 §4.2）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UiMode {
    /// 全屏透明特效，鼠标穿透，到时自动关闭
    Overlay,
    /// 可交互的小窗口
    Panel,
}

/// `render_ui` 工具的参数（需求 §4.1）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenderRequest {
    pub id: String,
    pub mode: UiMode,
    pub code: String,
    /// JavaScript 逻辑（可选），界面里用 `Host.run` 调用
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// 等用户在界面里做出选择（`Host.answer`），再把结果交还给模型
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ask: bool,
}

/// `mcp_manage` 工具的参数
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpManageRequest {
    /// list / add / update / remove / enable / disable
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<std::collections::BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<std::collections::BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_minutes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub always_confirm: Option<bool>,
}

/// `settings` 工具的参数
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub enum SettingsRequest {
    /// 打开设置窗口的某一页
    Open {
        #[serde(default)]
        page: Option<String>,
    },
    /// 查看当前设置
    Get,
    /// 把修改填进设置窗口，用户点「保存」才生效
    Set { changes: serde_json::Map<String, Value> },
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "tool", rename_all = "snake_case")]
pub enum ToolCall {
    Computer(ComputerAction),
    /// 危险操作前请求用户确认（需求 §5）
    RequestConfirmation { message: String },
    /// 绘制界面（需求 §4）
    RenderUi(RenderRequest),
    /// 用户明确要求压缩上下文；本次任务结束后由程序执行
    CompactContext,
    /// 查看某个 MCP 服务的工具（有缓存时不连接）
    McpListTools { server: String, refresh: bool },
    /// 调用 MCP 工具（按需连接）
    McpCall { server: String, tool_name: String, arguments: Value },
    /// 管理 MCP 服务配置
    McpManage(McpManageRequest),
    /// 找图片 / 视频并展示
    Media { request: MediaRequest },
    /// 调整屏幕上正在展示的窗口
    Window { request: WindowRequest },
    /// 直接操作自己画的界面
    Panel { request: PanelRequest },
    /// 保存、打开自己造过的界面
    Toolbox { request: ToolboxRequest },
    /// 查看个人手册，或起草修改（用户点「保存」才生效）
    Playbook { request: PlaybookRequest },
    /// 定时唤醒自己
    Schedule { request: ScheduleRequest },
    /// 打开、查看或修改本程序自己的设置
    Settings { request: SettingsRequest },
    /// 列出正在运行的应用和窗口
    UiApps,
    /// 读取应用的界面元素（app 为空表示前台应用；menu 指定时列出该菜单的菜单项）
    UiElements { app: Option<String>, menu: Option<String> },
    /// 按编号操作界面元素
    UiAct { id: u32, action: String, value: Option<String> },
    /// 打开应用（在运行就切到前台）；temporary 时任务结束后切回用户原来的应用
    AppOpen { app: String, temporary: bool },
    /// 模型给出的调用无法解析，原样把错误回给模型
    Invalid { name: String, error: String },
}

#[derive(Debug, Clone)]
pub struct Call {
    /// 协议里的 tool_use / tool_call id
    pub id: String,
    pub call: ToolCall,
}

/// 模型的一轮输出
#[derive(Debug, Clone)]
pub struct Turn {
    /// 原生格式的 assistant 消息，原样追加到历史
    pub assistant: Value,
    /// 本轮要执行的工具调用；为空表示任务结束
    pub calls: Vec<Call>,
    /// 本轮的文字输出；任务结束时即为给用户的一句话结果
    pub text: String,
    pub usage: Usage,
}

/// 工具执行结果
#[derive(Debug, Clone)]
pub enum ToolOutput {
    Text(String),
    Image(Screenshot),
    Error(String),
}

#[async_trait]
pub trait Provider: Send + Sync {
    /// 用于区分历史归属，如 `anthropic:claude-sonnet-5-5`
    fn id(&self) -> String;

    /// 构造一条用户消息（原生格式）
    fn user_message(&self, text: &str) -> Value;

    /// 构造一条 assistant 文字消息（任务被中断或出错时补齐历史，保持角色交替）
    fn assistant_message(&self, text: &str) -> Value;

    /// 若这条 assistant 消息里有工具调用，返回它们的 id（用于启动时补齐被中断的任务）
    fn pending_calls(&self, message: &Value) -> Vec<String>;

    /// 构造工具结果消息（原生格式，可能是多条）
    fn tool_results(&self, results: &[(String, ToolOutput)]) -> Vec<Value>;

    /// 让模型基于完整历史走一步
    async fn step(&self, system: &str, history: &[Value]) -> Result<Turn>;

    /// 把历史总结为记忆摘要（压缩用）。传入同一份系统提示，以便与正常请求共用缓存前缀。
    async fn summarize(&self, system: &str, instructions: &str, history: &[Value]) -> Result<String>;
}

/// 模型未配置时的占位实现（不会被用来执行任务）
pub fn placeholder() -> Box<dyn Provider> {
    Box::new(mock::MockProvider::new())
}

pub fn build(cfg: &LlmConfig) -> Result<Box<dyn Provider>> {
    Ok(match cfg.provider {
        ProviderKind::Mock => Box::new(mock::MockProvider::new()),
        ProviderKind::Anthropic => Box::new(anthropic::AnthropicProvider::new(cfg.clone())?),
        ProviderKind::Openai => Box::new(openai::OpenAiProvider::new(cfg.clone())?),
    })
}

/// 测试连接：拉取模型列表，返回可用的模型 id（设置窗口的「测试连接」）
pub async fn list_models(cfg: &LlmConfig) -> Result<Vec<String>> {
    let http = reqwest::Client::builder().timeout(std::time::Duration::from_secs(20)).build()?;
    let req = match cfg.provider {
        ProviderKind::Mock => return Ok(vec![]),
        ProviderKind::Openai => {
            let base = cfg.base_url.trim_end_matches('/');
            anyhow::ensure!(!base.is_empty(), "请填写接口地址");
            http.get(format!("{base}/models")).bearer_auth(&cfg.api_key)
        }
        ProviderKind::Anthropic => {
            let base = if cfg.base_url.is_empty() { "https://api.anthropic.com" } else { cfg.base_url.trim_end_matches('/') };
            http.get(format!("{base}/v1/models"))
                .header("x-api-key", &cfg.api_key)
                .header("anthropic-version", "2023-06-01")
        }
    };
    let resp = req.send().await?;
    let status = resp.status();
    let body: Value = resp.json().await.unwrap_or_default();
    if !status.is_success() {
        let msg = body["error"]["message"].as_str().map(str::to_string).unwrap_or_else(|| body.to_string());
        anyhow::bail!("HTTP {status}：{}", msg.chars().take(200).collect::<String>());
    }
    Ok(body["data"]
        .as_array()
        .map(|a| a.iter().filter_map(|m| m["id"].as_str().map(str::to_string)).collect())
        .unwrap_or_default())
}
