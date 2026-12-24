//! 单个 MCP 连接：建立连接、列出工具、调用工具。基于官方 Rust SDK `rmcp`。

use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use rmcp::model::{CallToolRequestParams, PaginatedRequestParams};
use rmcp::service::RunningService;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{ConfigureCommandExt, StreamableHttpClientTransport, TokioChildProcess};
use rmcp::{RoleClient, ServiceExt};
use serde_json::Value;

use super::{ServerConfig, ToolInfo, Transport};

pub type Client = RunningService<RoleClient, ()>;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);
const CALL_TIMEOUT: Duration = Duration::from_secs(120);

/// 建立连接（含 MCP 初始化握手）
pub async fn connect(config: &ServerConfig) -> Result<Client> {
    let fut = async {
        match &config.transport {
            Transport::Stdio { command, args, env } => {
                let cmd = tokio::process::Command::new(program(command)).configure(|c| {
                    #[cfg(windows)]
                    c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW：不闪出命令行窗口
                    // Python 写的服务在 Windows 上默认按系统编码输出，遇到中文会崩溃
                    #[cfg(windows)]
                    c.env("PYTHONUTF8", "1");
                    c.args(args).envs(env);
                    if let Some(path) = login_shell_path() {
                        // 用户自己的 env 里写了 PATH 时以用户的为准
                        if !env.contains_key("PATH") {
                            c.env("PATH", path);
                        }
                    }
                });
                // 丢弃服务的 stderr，避免日志刷屏；启动失败时由握手错误体现
                let (transport, _) = TokioChildProcess::builder(cmd)
                    .stderr(Stdio::null())
                    .spawn()
                    .with_context(|| format!("无法启动命令 `{command}`（检查是否已安装、是否在 PATH 中）"))?;
                ().serve(transport).await.map_err(|e| anyhow!("MCP 初始化失败：{e}"))
            }
            Transport::Http { url, headers } => {
                let mut cfg = StreamableHttpClientTransportConfig::with_uri(url.as_str());
                for (k, v) in headers {
                    let name = reqwest::header::HeaderName::from_bytes(k.as_bytes())
                        .with_context(|| format!("请求头名称不合法：{k}"))?;
                    let value = reqwest::header::HeaderValue::from_str(v)
                        .with_context(|| format!("请求头 {k} 的值不合法"))?;
                    cfg.custom_headers.insert(name, value);
                }
                let transport = StreamableHttpClientTransport::from_config(cfg);
                ().serve(transport).await.map_err(|e| anyhow!("MCP 初始化失败：{e}"))
            }
        }
    };
    tokio::time::timeout(CONNECT_TIMEOUT, fut)
        .await
        .map_err(|_| anyhow!("连接超时（{} 秒）", CONNECT_TIMEOUT.as_secs()))?
}

/// 列出全部工具（处理分页）
pub async fn list_tools(client: &Client) -> Result<Vec<ToolInfo>> {
    let mut tools = Vec::new();
    let mut cursor = None;
    loop {
        let params = cursor.map(|c| PaginatedRequestParams::default().with_cursor(Some(c)));
        let page = client.list_tools(params).await.map_err(|e| anyhow!("获取工具列表失败：{e}"))?;
        for t in page.tools {
            tools.push(ToolInfo {
                name: t.name.to_string(),
                description: t.description.map(|d| d.to_string()).unwrap_or_default(),
                input_schema: Value::Object((*t.input_schema).clone()),
            });
        }
        match page.next_cursor {
            Some(c) if !c.is_empty() => cursor = Some(c),
            _ => break,
        }
    }
    Ok(tools)
}

/// 调用工具，返回（结果文字, 是否为错误）
pub async fn call_tool(client: &Client, tool: &str, arguments: Value) -> Result<(String, bool)> {
    let mut params = CallToolRequestParams::new(tool.to_string());
    match arguments {
        Value::Object(map) => params = params.with_arguments(map),
        Value::Null => {}
        other => return Err(anyhow!("参数必须是 JSON 对象，收到：{other}")),
    }
    let result = tokio::time::timeout(CALL_TIMEOUT, client.call_tool(params))
        .await
        .map_err(|_| anyhow!("调用超时（{} 秒）", CALL_TIMEOUT.as_secs()))?
        .map_err(|e| anyhow!("调用失败：{e}"))?;

    // 按 JSON 形式读取内容块，兼容 SDK 版本间的类型变化
    let mut parts = Vec::new();
    for block in &result.content {
        let v = serde_json::to_value(block).unwrap_or_default();
        match v["type"].as_str() {
            Some("text") => parts.push(v["text"].as_str().unwrap_or_default().to_string()),
            Some("image") => parts.push(format!("[图片 {}]", v["mimeType"].as_str().unwrap_or("?"))),
            Some("audio") => parts.push(format!("[音频 {}]", v["mimeType"].as_str().unwrap_or("?"))),
            _ => parts.push(v.to_string()),
        }
    }
    if parts.is_empty()
        && let Some(s) = &result.structured_content
    {
        parts.push(s.to_string());
    }
    Ok((parts.join("\n"), result.is_error.unwrap_or(false)))
}

/// 测试连接：连上、取工具列表、断开（设置窗口和新增服务时使用）
pub async fn probe(config: &ServerConfig) -> Result<Vec<ToolInfo>> {
    let client = connect(config).await?;
    let tools = list_tools(&client).await;
    let _ = client.cancel().await;
    tools
}

/// 要启动的程序。npx、uvx 等在 Windows 上是 .cmd，系统只会自动补 .exe，所以自己到 PATH 里找
fn program(command: &str) -> std::path::PathBuf {
    #[cfg(windows)]
    if std::path::Path::new(command).extension().is_none() {
        let dirs = std::env::var_os("PATH").unwrap_or_default();
        let found = std::env::split_paths(&dirs)
            .flat_map(|d| ["exe", "cmd", "bat"].map(|ext| d.join(command).with_extension(ext)))
            .find(|p| p.is_file());
        if let Some(p) = found {
            return p;
        }
    }
    command.into()
}

/// 登录 shell 的 PATH。从访达或菜单栏启动的应用 PATH 很短，找不到 Homebrew / nvm 安装的 npx、uvx 等。
fn login_shell_path() -> Option<String> {
    static PATH: OnceLock<Option<String>> = OnceLock::new();
    PATH.get_or_init(|| {
        if cfg!(windows) {
            return None;
        }
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
        // -i 才会读 .zshrc（nvm 通常在这里初始化）；用标记包住输出，防止 shell 插件的输出混进来
        let out = std::process::Command::new(shell)
            .args(["-ilc", "printf '__DA_PATH__%s__DA_PATH__' \"$PATH\""])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let path = text.split("__DA_PATH__").nth(1)?.trim().to_string();
        (!path.is_empty()).then_some(path)
    })
    .clone()
}
