//! MCP（Model Context Protocol）客户端：让 Agent 使用外部 MCP 服务提供的工具。
//!
//! - 配置存在 SQLite（`mcp_servers` 表），没有配置文件；Agent 和设置窗口都能修改。
//! - **按需连接**：启动时不连接。工具列表在第一次连接时缓存进数据库，之后模型查看工具不用连接；
//!   真正调用工具时才连接，闲置超过设定时间自动断开（本地进程会被结束）。
//! - 模型通过固定的通用工具（mcp_list_tools / mcp_call / mcp_manage）使用 MCP，
//!   工具定义不随服务增减而变化，保证请求前缀稳定、缓存可命中。

mod client;
mod manager;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use client::probe;
pub use manager::{McpManager, load};

/// 工具结果最多保留的字符数，避免一次调用撑爆上下文
pub const MAX_RESULT_CHARS: usize = 20_000;
#[cfg(test)]
pub const TEST_PYTHON: &str = if cfg!(windows) { "python" } else { "python3" };
/// 默认闲置多久断开（分钟）
pub const DEFAULT_IDLE_MINUTES: u32 = 10;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Transport {
    /// 本地命令，通过标准输入输出通信，如 `npx -y @xxx/mcp-server`
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    /// 远程服务（Streamable HTTP）
    Http {
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
}

/// 一个 MCP 服务的配置
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServerConfig {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub transport: Transport,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_idle")]
    pub idle_minutes: u32,
    /// 每次调用该服务的工具都要用户确认（程序强制，不依赖模型判断）
    #[serde(default)]
    pub always_confirm: bool,
}

fn default_true() -> bool {
    true
}

fn default_idle() -> u32 {
    DEFAULT_IDLE_MINUTES
}

/// 存在数据库里的服务：配置 + 缓存的工具列表
#[derive(Debug, Clone)]
pub struct StoredServer {
    pub config: ServerConfig,
    /// 配置最后修改时间；连接时记下，配置变了就重连
    pub updated_at: String,
    pub tools: Option<Vec<ToolInfo>>,
}

/// 缓存的工具信息
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolInfo {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub input_schema: Value,
}

impl ServerConfig {
    /// 校验配置；返回给模型或用户看的错误
    pub fn validate(&self) -> Result<(), String> {
        let name_ok = !self.name.is_empty()
            && self.name.len() <= 40
            && self.name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !name_ok {
            return Err("服务名只能用英文字母、数字、- 和 _，不超过 40 个字符".into());
        }
        match &self.transport {
            Transport::Stdio { command, .. } if command.trim().is_empty() => Err("本地命令不能为空".into()),
            Transport::Http { url, .. } if !(url.starts_with("http://") || url.starts_with("https://")) => {
                Err("URL 必须以 http:// 或 https:// 开头".into())
            }
            _ => Ok(()),
        }
    }

    /// 给用户确认看的一段描述：完整命令或 URL；环境变量和请求头只显示名称，不显示值
    pub fn describe_for_confirm(&self) -> String {
        match &self.transport {
            Transport::Stdio { command, args, env } => {
                let mut s = format!("运行本地命令：{}", shell_join(command, args));
                if !env.is_empty() {
                    s.push_str(&format!("（环境变量：{}）", env.keys().cloned().collect::<Vec<_>>().join("、")));
                }
                s
            }
            Transport::Http { url, headers } => {
                let mut s = format!("连接远程服务：{url}");
                if !headers.is_empty() {
                    s.push_str(&format!("（请求头：{}）", headers.keys().cloned().collect::<Vec<_>>().join("、")));
                }
                s
            }
        }
    }
}

/// 把命令和参数拼成一行便于阅读（含空格的参数加引号）
pub fn shell_join(command: &str, args: &[String]) -> String {
    std::iter::once(command.to_string())
        .chain(args.iter().map(|a| if a.contains(' ') { format!("\"{a}\"") } else { a.clone() }))
        .collect::<Vec<_>>()
        .join(" ")
}

/// 截断过长的文本
pub fn truncate(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let head: String = text.chars().take(max_chars).collect();
    format!("{head}\n…（结果过长，已截断，原文共 {count} 个字符）")
}
