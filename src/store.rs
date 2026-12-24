//! SQLite 存储：任务、消息（对话历史）、动作、压缩记录。
//!
//! 对话历史以各协议的原生 JSON 保存，截图从 JSON 中剥离为单独的 JPEG 文件，
//! 只在 JSON 中留下 `@shot:<文件名>` 引用。读取时再还原为 base64，
//! 保证重启后能逐字节还原同一段历史（缓存与 thinking 块才能继续有效）。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use chrono::{DateTime, Local};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use crate::llm::{RenderRequest, Usage};
use crate::toolbox::SavedTool;
use crate::schedule::{Repeat, Schedule};
use crate::mcp::{ServerConfig, StoredServer, ToolInfo};

const SHOT_REF: &str = "@shot:";
const JPEG_B64_MAGIC: &str = "/9j/";
/// 小于这个长度的字符串不可能是截图，直接跳过
const MIN_IMAGE_B64_LEN: usize = 1024;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS tasks (
    id            INTEGER PRIMARY KEY,
    created_at    TEXT    NOT NULL,
    finished_at   TEXT,
    input_kind    TEXT    NOT NULL,            -- text | voice | schedule
    instruction   TEXT    NOT NULL,
    status        TEXT    NOT NULL,            -- running | done | failed | cancelled
    result        TEXT,
    steps         INTEGER NOT NULL DEFAULT 0,
    input_tokens  INTEGER NOT NULL DEFAULT 0,
    output_tokens INTEGER NOT NULL DEFAULT 0,
    cache_read_tokens INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS messages (
    id         INTEGER PRIMARY KEY,
    task_id    INTEGER REFERENCES tasks(id),
    provider   TEXT    NOT NULL,
    role       TEXT    NOT NULL,
    content    TEXT    NOT NULL,               -- 协议原生 JSON，截图为 @shot: 引用
    compacted  INTEGER NOT NULL DEFAULT 0,
    created_at TEXT    NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_messages_active ON messages(compacted, provider, id);
CREATE TABLE IF NOT EXISTS actions (
    id          INTEGER PRIMARY KEY,
    task_id     INTEGER NOT NULL REFERENCES tasks(id),
    seq         INTEGER NOT NULL,
    action      TEXT    NOT NULL,              -- JSON
    duration_ms INTEGER NOT NULL,
    confirmed   INTEGER,                       -- 仅 request_confirmation：1 同意 / 0 拒绝
    error       TEXT,
    created_at  TEXT    NOT NULL
);
CREATE TABLE IF NOT EXISTS mcp_servers (
    name             TEXT PRIMARY KEY,
    config           TEXT NOT NULL,            -- ServerConfig JSON
    tools            TEXT,                     -- 缓存的工具列表 JSON（首次连接后写入）
    tools_updated_at TEXT,
    created_at       TEXT NOT NULL,
    updated_at       TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS schedules (
    id         INTEGER PRIMARY KEY,
    created_at TEXT    NOT NULL,
    due_at     TEXT    NOT NULL,               -- 约定时间
    repeat     TEXT    NOT NULL,               -- Repeat JSON
    title      TEXT    NOT NULL,               -- 给用户看的一句短提醒
    note       TEXT    NOT NULL,               -- Agent 写给未来自己的便条
    origin     TEXT    NOT NULL,               -- 设定时用户的原话
    status     TEXT    NOT NULL                -- pending | done | cancelled
);
CREATE TABLE IF NOT EXISTS saved_tools (
    id          TEXT PRIMARY KEY,
    name        TEXT NOT NULL,
    description TEXT NOT NULL,
    request     TEXT NOT NULL,                 -- RenderRequest JSON
    created_at  TEXT NOT NULL,
    updated_at  TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS tool_data (             -- 画出来的界面自己保存的内容
    tool  TEXT NOT NULL,
    key   TEXT NOT NULL,
    value TEXT NOT NULL,
    PRIMARY KEY (tool, key)
);
CREATE TABLE IF NOT EXISTS tool_reminders (        -- 工具设的提醒，窗口关掉也会到点弹出
    tool   TEXT    NOT NULL,
    key    TEXT    NOT NULL,
    due_at INTEGER NOT NULL,                       -- Unix 秒
    text   TEXT    NOT NULL,
    PRIMARY KEY (tool, key)
);
CREATE TABLE IF NOT EXISTS compactions (
    id              INTEGER PRIMARY KEY,
    created_at      TEXT    NOT NULL,
    provider        TEXT    NOT NULL,
    summary         TEXT    NOT NULL,
    last_message_id INTEGER
);
"#;

pub struct Store {
    conn: Connection,
    shots_dir: PathBuf,
}

/// 一天的 token 用量
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DayUsage {
    pub day: String,
    pub tasks: u64,
    /// 没有命中缓存的输入
    pub input: u64,
    pub output: u64,
    /// 命中缓存的输入（便宜得多）
    pub cached: u64,
}

impl DayUsage {
    pub fn total(&self) -> u64 {
        self.input + self.output + self.cached
    }
}

/// 启动时恢复的对话状态
pub struct ActiveConversation {
    pub summary: Option<String>,
    pub messages: Vec<Value>,
}

#[derive(Debug, Clone, Copy)]
pub enum TaskStatus {
    Done,
    Failed,
    Cancelled,
}

impl TaskStatus {
    fn as_str(self) -> &'static str {
        match self {
            TaskStatus::Done => "done",
            TaskStatus::Failed => "failed",
            TaskStatus::Cancelled => "cancelled",
        }
    }
}

fn now() -> String {
    chrono::Local::now().to_rfc3339()
}

impl Store {
    pub fn open(db_file: &Path, shots_dir: &Path) -> Result<Self> {
        let conn = Connection::open(db_file)
            .with_context(|| format!("打开数据库失败: {}", db_file.display()))?;
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;")?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self { conn, shots_dir: shots_dir.to_path_buf() })
    }

    /// 把上次运行时没结束的任务标记为中断，返回条数
    pub fn mark_stale_tasks(&self) -> Result<usize> {
        Ok(self.conn.execute(
            "UPDATE tasks SET status = 'cancelled', result = '程序被关闭，任务中断', finished_at = ?1
             WHERE status = 'running'",
            params![now()],
        )?)
    }

    pub fn add_schedule(&self, due: DateTime<Local>, repeat: Repeat, title: &str, note: &str, origin: &str) -> Result<Schedule> {
        let created_at = Local::now();
        self.conn.execute(
            "INSERT INTO schedules (created_at, due_at, repeat, title, note, origin, status) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending')",
            params![created_at.to_rfc3339(), due.to_rfc3339(), serde_json::to_string(&repeat)?, title, note, origin],
        )?;
        let id = self.conn.last_insert_rowid();
        Ok(Schedule { id, created_at, due, repeat, title: title.into(), note: note.into(), origin: origin.into() })
    }

    /// 还没到点的定时，按时间排序
    pub fn pending_schedules(&self) -> Result<Vec<Schedule>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT id, created_at, due_at, repeat, title, note, origin FROM schedules WHERE status = 'pending'")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get(4)?, r.get(5)?, r.get(6)?))
        })?;
        let time = |s: &str| anyhow::Ok(DateTime::parse_from_rfc3339(s)?.with_timezone(&Local));
        let mut list = Vec::new();
        for row in rows {
            let (id, created, due, repeat, title, note, origin) = row?;
            let repeat = serde_json::from_str(&repeat)?;
            list.push(Schedule { id, created_at: time(&created)?, due: time(&due)?, repeat, title, note, origin });
        }
        list.sort_by_key(|s| s.due);
        Ok(list)
    }

    /// 开始执行一次定时：重复的改到下一次，否则标记完成
    pub fn advance_schedule(&self, schedule: &Schedule) -> Result<()> {
        match schedule.next(Local::now()) {
            Some(next) => self.conn.execute(
                "UPDATE schedules SET due_at = ?2 WHERE id = ?1 AND status = 'pending'",
                params![schedule.id, next.to_rfc3339()],
            )?,
            None => self.conn.execute(
                "UPDATE schedules SET status = 'done' WHERE id = ?1 AND status = 'pending'",
                params![schedule.id],
            )?,
        };
        Ok(())
    }

    pub fn cancel_schedule(&self, id: i64) -> Result<bool> {
        Ok(self
            .conn
            .execute("UPDATE schedules SET status = 'cancelled' WHERE id = ?1 AND status = 'pending'", params![id])?
            > 0)
    }

    /// 最近一次成功画出的、指定 id 的界面（重启后也能找到）
    pub fn last_drawn(&self, id: &str) -> Result<Option<RenderRequest>> {
        let json: Option<String> = self
            .conn
            .query_row(
                "SELECT action FROM actions WHERE error IS NULL AND json_extract(action, '$.tool') = 'render_ui'
                 AND json_extract(action, '$.id') = ?1 ORDER BY id DESC LIMIT 1",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(json.map(|j| serde_json::from_str(&j)).transpose()?)
    }

    /// 保存（同 id 覆盖）
    pub fn save_tool(&self, tool: &SavedTool) -> Result<()> {
        self.conn.execute(
            "INSERT INTO saved_tools (id, name, description, request, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?5)
             ON CONFLICT(id) DO UPDATE SET name = ?2, description = ?3, request = ?4, updated_at = ?5",
            params![tool.request.id, tool.name, tool.description, serde_json::to_string(&tool.request)?, now()],
        )?;
        Ok(())
    }

    pub fn saved_tools(&self) -> Result<Vec<SavedTool>> {
        let mut stmt = self.conn.prepare_cached("SELECT name, description, request FROM saved_tools ORDER BY created_at")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, String>(2)?)))?;
        rows.map(|r| {
            let (name, description, request) = r?;
            Ok(SavedTool { name, description, request: serde_json::from_str(&request)? })
        })
        .collect()
    }

    /// 连同它保存的内容一起删除
    pub fn delete_tool(&self, id: &str) -> Result<bool> {
        self.conn.execute("DELETE FROM tool_data WHERE tool = ?1", params![id])?;
        self.conn.execute("DELETE FROM tool_reminders WHERE tool = ?1", params![id])?;
        Ok(self.conn.execute("DELETE FROM saved_tools WHERE id = ?1", params![id])? > 0)
    }

    pub fn tool_data(&self, tool: &str) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare_cached("SELECT key, value FROM tool_data WHERE tool = ?1 ORDER BY key")?;
        let rows = stmt.query_map(params![tool], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// 空值表示删除这一项
    pub fn set_tool_data(&self, tool: &str, key: &str, value: &str) -> Result<()> {
        if value.is_empty() {
            self.conn.execute("DELETE FROM tool_data WHERE tool = ?1 AND key = ?2", params![tool, key])?;
            return Ok(());
        }
        self.conn.execute(
            "INSERT INTO tool_data (tool, key, value) VALUES (?1, ?2, ?3) ON CONFLICT(tool, key) DO UPDATE SET value = ?3",
            params![tool, key, value],
        )?;
        Ok(())
    }

    /// 设置提醒（同一个键覆盖）
    pub fn set_reminder(&self, tool: &str, key: &str, due_at: i64, text: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO tool_reminders (tool, key, due_at, text) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(tool, key) DO UPDATE SET due_at = ?3, text = ?4",
            params![tool, key, due_at, text],
        )?;
        Ok(())
    }

    pub fn cancel_reminder(&self, tool: &str, key: &str) -> Result<()> {
        self.conn.execute("DELETE FROM tool_reminders WHERE tool = ?1 AND key = ?2", params![tool, key])?;
        Ok(())
    }

    /// 某个工具的提醒数量，以及指定键的到点时间
    pub fn reminder(&self, tool: &str, key: &str) -> Result<(i64, Option<i64>)> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*), MAX(CASE WHEN key = ?2 THEN due_at END) FROM tool_reminders WHERE tool = ?1",
            params![tool, key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    }

    pub fn next_reminder(&self) -> Result<Option<i64>> {
        Ok(self.conn.query_row("SELECT MIN(due_at) FROM tool_reminders", [], |r| r.get(0))?)
    }

    /// 取出并删除已经到点的提醒：(到点时间, 文字)
    pub fn take_due_reminders(&self, now: i64) -> Result<Vec<(i64, String)>> {
        let mut stmt = self
            .conn
            .prepare_cached("DELETE FROM tool_reminders WHERE due_at <= ?1 RETURNING due_at, text")?;
        let rows = stmt.query_map(params![now], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let mut list: Vec<_> = rows.collect::<rusqlite::Result<_>>()?;
        list.sort();
        Ok(list)
    }

    /// 从某天（含，`YYYY-MM-DD`）起每天的用量，没有任务的日子不返回
    pub fn daily_usage(&self, since: &str) -> Result<Vec<DayUsage>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT substr(created_at, 1, 10) AS day, COUNT(*), SUM(input_tokens), SUM(output_tokens), SUM(cache_read_tokens)
             FROM tasks WHERE day >= ?1 GROUP BY day ORDER BY day",
        )?;
        let rows = stmt.query_map(params![since], |r| {
            let n = |i| r.get::<_, i64>(i).map(|v| v as u64);
            Ok(DayUsage { day: r.get(0)?, tasks: n(1)?, input: n(2)?, output: n(3)?, cached: n(4)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn create_task(&self, instruction: &str, input_kind: &str) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO tasks (created_at, input_kind, instruction, status) VALUES (?1, ?2, ?3, 'running')",
            params![now(), input_kind, instruction],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn finish_task(
        &self,
        task_id: i64,
        status: TaskStatus,
        result: &str,
        steps: u32,
        usage: &Usage,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE tasks SET finished_at = ?1, status = ?2, result = ?3, steps = ?4,
                 input_tokens = ?5, output_tokens = ?6, cache_read_tokens = ?7 WHERE id = ?8",
            params![
                now(),
                status.as_str(),
                result,
                steps,
                usage.input_tokens as i64,
                usage.output_tokens as i64,
                usage.cache_read_tokens as i64,
                task_id
            ],
        )?;
        Ok(())
    }

    /// 追加一条对话消息（只追加，永不修改）。
    pub fn append_message(&self, task_id: Option<i64>, provider: &str, message: &Value) -> Result<i64> {
        let role = message.get("role").and_then(Value::as_str).unwrap_or("unknown");
        let mut stored = message.clone();
        self.externalize_images(&mut stored)?;
        self.conn.execute(
            "INSERT INTO messages (task_id, provider, role, content, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![task_id, provider, role, serde_json::to_string(&stored)?, now()],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn record_action(
        &self,
        task_id: i64,
        seq: u32,
        action: &Value,
        duration_ms: u64,
        confirmed: Option<bool>,
        error: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO actions (task_id, seq, action, duration_ms, confirmed, error, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![task_id, seq, action.to_string(), duration_ms as i64, confirmed, error, now()],
        )?;
        Ok(())
    }

    /// 读取当前生效的对话：最近一次压缩的摘要 + 之后该 provider 的未压缩消息。
    pub fn load_active(&self, provider: &str) -> Result<ActiveConversation> {
        let summary: Option<String> = self
            .conn
            .query_row("SELECT summary FROM compactions ORDER BY id DESC LIMIT 1", [], |r| r.get(0))
            .optional()?;

        let other_providers: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM messages WHERE compacted = 0 AND provider != ?1",
            params![provider],
            |r| r.get(0),
        )?;
        if other_providers > 0 {
            // 切换了模型：其他 provider 的原生消息无法直接复用，Agent 只能看到摘要。
            tracing::warn!("存在 {other_providers} 条其他模型的未压缩消息，本次不加载");
        }

        let mut stmt = self.conn.prepare(
            "SELECT content FROM messages WHERE compacted = 0 AND provider = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![provider], |r| r.get::<_, String>(0))?;
        let mut messages = Vec::new();
        for row in rows {
            let mut value: Value = serde_json::from_str(&row?)?;
            self.internalize_images(&mut value)?;
            messages.push(value);
        }
        Ok(ActiveConversation { summary, messages })
    }

    /// 记录一次压缩：之前的消息标记为已压缩，并删除它们引用的截图文件。
    pub fn record_compaction(&mut self, provider: &str, summary: &str) -> Result<()> {
        let tx = self.conn.transaction()?;
        let last_id: Option<i64> =
            tx.query_row("SELECT MAX(id) FROM messages WHERE compacted = 0", [], |r| r.get(0))?;

        let mut shot_files = Vec::new();
        {
            let mut stmt = tx.prepare("SELECT content FROM messages WHERE compacted = 0")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for row in rows {
                collect_shot_refs(&serde_json::from_str(&row?)?, &mut shot_files);
            }
        }

        tx.execute("UPDATE messages SET compacted = 1 WHERE compacted = 0", [])?;
        tx.execute(
            "INSERT INTO compactions (created_at, provider, summary, last_message_id) VALUES (?1, ?2, ?3, ?4)",
            params![now(), provider, summary, last_id],
        )?;
        tx.commit()?;

        for name in shot_files {
            let _ = std::fs::remove_file(self.shots_dir.join(name));
        }
        Ok(())
    }

    // ---------------- MCP 服务配置 ----------------

    pub fn list_mcp_servers(&self) -> Result<Vec<StoredServer>> {
        let mut stmt = self
            .conn
            .prepare("SELECT config, updated_at, tools FROM mcp_servers ORDER BY name")?;
        let rows = stmt.query_map([], row_to_server)?;
        rows.map(|r| r?).collect()
    }

    pub fn get_mcp_server(&self, name: &str) -> Result<Option<StoredServer>> {
        let row = self
            .conn
            .query_row(
                "SELECT config, updated_at, tools FROM mcp_servers WHERE name = ?1",
                params![name],
                row_to_server,
            )
            .optional()?;
        row.transpose()
    }

    /// 新增或修改配置。配置有变化时清空工具缓存（命令或地址变了，工具也可能变了）。
    pub fn upsert_mcp_server(&self, config: &ServerConfig) -> Result<()> {
        let json = serde_json::to_string(config)?;
        let existing = self.get_mcp_server(&config.name)?;
        let now = now();
        match existing {
            None => {
                self.conn.execute(
                    "INSERT INTO mcp_servers (name, config, created_at, updated_at) VALUES (?1, ?2, ?3, ?3)",
                    params![config.name, json, now],
                )?;
            }
            Some(old) if old.config.transport != config.transport => {
                self.conn.execute(
                    "UPDATE mcp_servers SET config = ?2, updated_at = ?3, tools = NULL, tools_updated_at = NULL WHERE name = ?1",
                    params![config.name, json, now],
                )?;
            }
            Some(_) => {
                self.conn.execute(
                    "UPDATE mcp_servers SET config = ?2, updated_at = ?3 WHERE name = ?1",
                    params![config.name, json, now],
                )?;
            }
        }
        Ok(())
    }

    pub fn delete_mcp_server(&self, name: &str) -> Result<bool> {
        Ok(self.conn.execute("DELETE FROM mcp_servers WHERE name = ?1", params![name])? > 0)
    }

    pub fn save_mcp_tools(&self, name: &str, tools: &[ToolInfo]) -> Result<()> {
        self.conn.execute(
            "UPDATE mcp_servers SET tools = ?2, tools_updated_at = ?3 WHERE name = ?1",
            params![name, serde_json::to_string(tools)?, now()],
        )?;
        Ok(())
    }

    /// 把 JSON 中的截图 base64 写成文件，原位置替换为 `@shot:<文件名>`。
    fn externalize_images(&self, value: &mut Value) -> Result<()> {
        match value {
            Value::String(s) if s.len() >= MIN_IMAGE_B64_LEN => {
                let (prefix, payload) = match s.find(JPEG_B64_MAGIC) {
                    Some(i) => s.split_at(i),
                    None => return Ok(()),
                };
                if !(prefix.is_empty() || prefix.starts_with("data:image/jpeg;base64,")) {
                    return Ok(());
                }
                let bytes = B64.decode(payload).context("截图 base64 解码失败")?;
                let name = new_shot_name();
                std::fs::write(self.shots_dir.join(&name), bytes)?;
                *s = format!("{prefix}{SHOT_REF}{name}");
            }
            Value::Array(items) => {
                for item in items {
                    self.externalize_images(item)?;
                }
            }
            Value::Object(map) => {
                for (_, item) in map.iter_mut() {
                    self.externalize_images(item)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn internalize_images(&self, value: &mut Value) -> Result<()> {
        match value {
            Value::String(s) => {
                if let Some(i) = s.find(SHOT_REF) {
                    let name = &s[i + SHOT_REF.len()..];
                    let bytes = std::fs::read(self.shots_dir.join(name))
                        .with_context(|| format!("截图文件丢失: {name}"))?;
                    *s = format!("{}{}", &s[..i], B64.encode(bytes));
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.internalize_images(item)?;
                }
            }
            Value::Object(map) => {
                for (_, item) in map.iter_mut() {
                    self.internalize_images(item)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn row_to_server(row: &rusqlite::Row) -> rusqlite::Result<Result<StoredServer>> {
    let config: String = row.get(0)?;
    let updated_at: String = row.get(1)?;
    let tools: Option<String> = row.get(2)?;
    Ok((|| {
        Ok(StoredServer {
            config: serde_json::from_str(&config)?,
            updated_at,
            tools: tools.map(|t| serde_json::from_str(&t)).transpose()?,
        })
    })())
}

fn collect_shot_refs(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(s) => {
            if let Some(i) = s.find(SHOT_REF) {
                out.push(s[i + SHOT_REF.len()..].to_string());
            }
        }
        Value::Array(items) => items.iter().for_each(|v| collect_shot_refs(v, out)),
        Value::Object(map) => map.values().for_each(|v| collect_shot_refs(v, out)),
        _ => {}
    }
}

fn new_shot_name() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}-{n}.jpg", chrono::Local::now().format("%Y%m%d-%H%M%S%.3f"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_data_and_usage() {
        let dir = std::env::temp_dir().join(format!("desk-agent-store-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("t.sqlite3"), &dir).unwrap();

        // 从操作记录里找回最近一次成功画出的界面
        let task = store.create_task("画", "text").unwrap();
        let draw = |code: &str| serde_json::json!({ "tool": "render_ui", "id": "todo", "mode": "panel", "code": code });
        store.record_action(task, 1, &draw("旧"), 1, None, None).unwrap();
        store.record_action(task, 2, &draw("新"), 1, None, None).unwrap();
        store.record_action(task, 3, &draw("坏的"), 1, None, Some("编译失败")).unwrap();
        let request = store.last_drawn("todo").unwrap().unwrap();
        assert_eq!(request.code, "新");
        assert!(store.last_drawn("没有").unwrap().is_none());

        let mut tool = SavedTool { name: "待办".into(), description: String::new(), request };
        store.save_tool(&tool).unwrap();
        tool.name = "我的待办".into();
        store.save_tool(&tool).unwrap();
        let saved = store.saved_tools().unwrap();
        assert_eq!((saved.len(), saved[0].name.as_str()), (1, "我的待办"));

        store.set_tool_data("todo", "a", "买菜").unwrap();
        store.set_tool_data("todo", "a", "买水果").unwrap();
        store.set_tool_data("todo", "b", "x").unwrap();
        store.set_tool_data("todo", "b", "").unwrap();
        store.set_reminder("todo", "x", 100, "旧").unwrap();
        store.set_reminder("todo", "x", 200, "新").unwrap();
        store.set_reminder("todo", "y", 150, "先").unwrap();
        assert_eq!(store.reminder("todo", "x").unwrap(), (2, Some(200)));
        assert_eq!(store.next_reminder().unwrap(), Some(150));
        assert!(store.take_due_reminders(149).unwrap().is_empty());
        assert_eq!(store.take_due_reminders(200).unwrap(), [(150, "先".to_string()), (200, "新".to_string())]);
        assert_eq!((store.next_reminder().unwrap(), store.reminder("todo", "x").unwrap()), (None, (0, None)));
        assert_eq!(store.tool_data("todo").unwrap(), [("a".to_string(), "买水果".to_string())]);
        assert!(store.delete_tool("todo").unwrap() && !store.delete_tool("todo").unwrap());
        assert!(store.tool_data("todo").unwrap().is_empty());

        let usage = Usage { input_tokens: 100, output_tokens: 20, cache_read_tokens: 900, cache_write_tokens: 0 };
        store.finish_task(task, TaskStatus::Done, "好", 1, &usage).unwrap();
        let today = Local::now().format("%Y-%m-%d").to_string();
        let days = store.daily_usage(&today).unwrap();
        assert_eq!((days.len(), days[0].tasks, days[0].total()), (1, 1, 1020));
        assert!(store.daily_usage("9999-01-01").unwrap().is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }
}
