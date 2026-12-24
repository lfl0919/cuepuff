//! 连接管理：按需连接、复用、闲置断开、配置变化后重连。由 Agent 独占使用。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use serde_json::Value;

use super::client::{self, Client};
use super::{StoredServer, ToolInfo};
use crate::store::Store;

struct Connection {
    client: Client,
    last_used: Instant,
    idle: Duration,
    /// 连接时的配置版本；配置被修改后需要重连
    config_version: String,
}

pub struct CallOutcome {
    pub text: String,
    pub is_error: bool,
    /// 本次顺便获取到的工具列表（需要写回数据库）
    pub fetched_tools: Option<Vec<ToolInfo>>,
}

#[derive(Default)]
pub struct McpManager {
    connections: HashMap<String, Connection>,
}

impl McpManager {
    /// 当前是否已连接
    pub fn is_connected(&self, name: &str) -> bool {
        self.connections.contains_key(name)
    }

    /// 查看某个服务的工具。有缓存就直接返回（不连接）；没有缓存或要求刷新时才连接。
    /// 返回（工具列表, 是否是新获取的——新获取的需要由调用方写回数据库）
    pub async fn list_tools(&mut self, server: &StoredServer, refresh: bool) -> Result<(Vec<ToolInfo>, bool)> {
        if !refresh && let Some(tools) = &server.tools {
            return Ok((tools.clone(), false));
        }
        let client = self.ensure(server).await?;
        Ok((client::list_tools(client).await?, true))
    }

    /// 调用工具（按需连接）
    pub async fn call(&mut self, server: &StoredServer, tool: &str, arguments: Value) -> Result<CallOutcome> {
        let name = &server.config.name;
        let first_connect = !self.is_connected(name);
        let client = self.ensure(server).await?;
        // 第一次连接且还没有缓存工具列表时，顺便获取，由调用方写回数据库
        let fetched_tools = if first_connect && server.tools.is_none() {
            client::list_tools(client).await.ok()
        } else {
            None
        };
        let result = client::call_tool(client, tool, arguments).await;
        if let Some(c) = self.connections.get_mut(name) {
            c.last_used = Instant::now();
        }
        if result.is_err() {
            // 连接可能已经坏了（进程退出、网络断开），断开以便下次重连
            self.disconnect(name).await;
        }
        let (text, is_error) = result?;
        Ok(CallOutcome { text, is_error, fetched_tools })
    }

    /// 断开指定服务（配置被修改、删除或停用时调用）
    pub async fn disconnect(&mut self, name: &str) {
        if let Some(c) = self.connections.remove(name) {
            tracing::info!("断开 MCP 服务 {name}");
            let _ = c.client.cancel().await;
        }
    }

    pub async fn disconnect_all(&mut self) {
        let names: Vec<String> = self.connections.keys().cloned().collect();
        for name in names {
            self.disconnect(&name).await;
        }
    }

    /// 最早一个连接闲置到期的时刻；没有连接时返回 None
    pub fn next_expiry(&self) -> Option<Instant> {
        self.connections.values().map(|c| c.last_used + c.idle).min()
    }

    /// 断开闲置超时的连接。由 Agent 工作线程在 `next_expiry` 时调用。
    pub async fn reap_idle(&mut self, now: Instant) {
        let expired: Vec<String> = self
            .connections
            .iter()
            .filter(|(_, c)| now.saturating_duration_since(c.last_used) >= c.idle)
            .map(|(n, _)| n.clone())
            .collect();
        for name in expired {
            tracing::info!("MCP 服务 {name} 闲置超时");
            self.disconnect(&name).await;
        }
    }

    /// 取得可用连接：已连接且配置未变就复用，否则（重新）连接
    async fn ensure(&mut self, server: &StoredServer) -> Result<&Client> {
        let name = &server.config.name;
        let stale = self.connections.get(name).is_some_and(|c| c.config_version != server.updated_at);
        if stale {
            self.disconnect(name).await;
        }
        if !self.connections.contains_key(name) {
            tracing::info!("连接 MCP 服务 {name}");
            let client = client::connect(&server.config).await?;
            self.connections.insert(
                name.clone(),
                Connection {
                    client,
                    last_used: Instant::now(),
                    idle: Duration::from_secs(u64::from(server.config.idle_minutes.max(1)) * 60),
                    config_version: server.updated_at.clone(),
                },
            );
        }
        let conn = self.connections.get_mut(name).expect("刚刚插入");
        conn.last_used = Instant::now();
        Ok(&conn.client)
    }
}

/// 读取一个可用的服务配置（不存在或已停用时报错）
pub fn load(store: &Store, name: &str) -> Result<StoredServer> {
    let server = store.get_mcp_server(name)?.ok_or_else(|| anyhow!("没有名为 {name} 的 MCP 服务"))?;
    if !server.config.enabled {
        return Err(anyhow!("MCP 服务 {name} 已停用"));
    }
    Ok(server)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::*;
    use crate::mcp::{ServerConfig, Transport};

    fn starts(log: &std::path::Path) -> usize {
        std::fs::read_to_string(log).map(|s| s.lines().count()).unwrap_or(0)
    }

    /// 模拟 Agent 的用法：读配置 → 调用 → 把新获取的工具写回
    async fn call(mgr: &mut McpManager, store: &Store, tool: &str, args: Value) -> Result<(String, bool)> {
        let server = load(store, "echo-test")?;
        let out = mgr.call(&server, tool, args).await?;
        if let Some(t) = out.fetched_tools {
            store.save_mcp_tools("echo-test", &t)?;
        }
        Ok((out.text, out.is_error))
    }

    fn alive(pid: &str) -> bool {
        if cfg!(windows) {
            let filter = format!("PID eq {pid}");
            let out = std::process::Command::new("tasklist").args(["/NH", "/FO", "CSV", "/FI", &filter]).output();
            return out.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains(&format!("\"{pid}\"")));
        }
        std::process::Command::new("kill").args(["-0", pid]).status().is_ok_and(|s| s.success())
    }

    /// 用 tests/fixtures 里的 Python MCP 服务验证：按需连接、缓存工具、复用、闲置断开、配置变化重连、停用
    #[tokio::test]
    async fn lazy_connect_reuse_idle_and_reconnect() {
        let dir = std::env::temp_dir().join(format!("desk-agent-mcp-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("shots")).unwrap();
        let store = Store::open(&dir.join("t.sqlite3"), &dir.join("shots")).unwrap();
        let log = dir.join("starts.log");
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/mcp_echo_server.py");
        let mut config = ServerConfig {
            name: "echo-test".into(),
            description: "测试服务".into(),
            transport: Transport::Stdio {
                command: crate::mcp::TEST_PYTHON.into(),
                args: vec![script.into()],
                env: BTreeMap::from([("MCP_TEST_LOG".into(), log.display().to_string())]),
            },
            enabled: true,
            idle_minutes: 10,
            always_confirm: false,
        };
        store.upsert_mcp_server(&config).unwrap();
        let mut mgr = McpManager::default();

        // 1. 保存配置不会连接
        assert_eq!(starts(&log), 0);

        // 2. 第一次调用才连接，并顺便缓存工具列表
        let (text, is_error) = call(&mut mgr, &store, "echo", json!({"text": "你好"})).await.unwrap();
        assert_eq!((text.as_str(), is_error), ("你好", false));
        assert_eq!(starts(&log), 1);
        assert_eq!(store.get_mcp_server("echo-test").unwrap().unwrap().tools.unwrap().len(), 3);

        // 3. 查看工具走缓存；再次调用复用同一个进程
        let server = load(&store, "echo-test").unwrap();
        let (tools, fetched) = mgr.list_tools(&server, false).await.unwrap();
        assert_eq!((tools.len(), fetched), (3, false));
        let (pid1, _) = call(&mut mgr, &store, "pid", json!({})).await.unwrap();
        let (pid2, _) = call(&mut mgr, &store, "pid", json!({})).await.unwrap();
        assert_eq!(pid1, pid2);
        assert_eq!(starts(&log), 1);
        let (sum, _) = call(&mut mgr, &store, "add", json!({"a": 2, "b": 3})).await.unwrap();
        assert_eq!(sum, "5");
        let (_, unknown_is_error) = call(&mut mgr, &store, "nope", json!({})).await.unwrap();
        assert!(unknown_is_error);

        // 4. 闲置超时：断开连接，进程结束
        let expiry = mgr.next_expiry().unwrap().saturating_duration_since(Instant::now());
        assert!(expiry > Duration::from_secs(9 * 60) && expiry <= Duration::from_secs(10 * 60));
        mgr.reap_idle(Instant::now() + Duration::from_secs(9 * 60)).await;
        assert!(mgr.is_connected("echo-test"), "未到 10 分钟不应断开");
        mgr.reap_idle(Instant::now() + Duration::from_secs(11 * 60)).await;
        assert!(!mgr.is_connected("echo-test"));
        assert_eq!(mgr.next_expiry(), None);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!alive(&pid1), "闲置断开后进程 {pid1} 应已结束");

        // 5. 再用时自动重连
        let (pid3, _) = call(&mut mgr, &store, "pid", json!({})).await.unwrap();
        assert_ne!(pid3, pid1);
        assert_eq!(starts(&log), 2);

        // 6. 配置被修改后，下次调用自动重连
        config.description = "改过的说明".into();
        store.upsert_mcp_server(&config).unwrap();
        let (pid4, _) = call(&mut mgr, &store, "pid", json!({})).await.unwrap();
        assert_ne!(pid4, pid3);
        assert_eq!(starts(&log), 3);

        // 7. 停用后不能调用
        config.enabled = false;
        store.upsert_mcp_server(&config).unwrap();
        let err = call(&mut mgr, &store, "pid", json!({})).await.unwrap_err();
        assert!(err.to_string().contains("已停用"), "{err}");

        mgr.disconnect_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
