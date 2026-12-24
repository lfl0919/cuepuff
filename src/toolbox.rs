//! 工具箱：把 Agent 现场造的界面留下来，下次直接打开，不用重新画。

use serde::{Deserialize, Serialize};

use crate::llm::RenderRequest;

/// 每个工具最多保存的内容
pub const MAX_KEYS: usize = 500;
pub const MAX_VALUE_CHARS: usize = 100_000;
pub const MAX_LIST_ITEMS: usize = 5000;

/// `toolbox` 工具的参数
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolboxRequest {
    /// save / open / list / delete
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SavedTool {
    /// 用户叫它的名字，如「番茄钟」
    pub name: String,
    pub description: String,
    /// `request.id` 就是工具的 id
    pub request: RenderRequest,
}

impl SavedTool {
    pub fn describe(&self) -> String {
        let more = if self.description.is_empty() { String::new() } else { format!("：{}", self.description) };
        format!("- {}（id：{}）{more}", self.name, self.request.id)
    }
}

/// 整句话就是「打开 + 工具名」时返回那个工具，可以跳过模型直接打开。
/// 只认完整匹配，多一个字都交给模型理解，避免误触发。
pub fn match_direct<'a>(text: &str, tools: &'a [SavedTool]) -> Option<&'a SavedTool> {
    let clean = |s: &str| -> String {
        s.trim().trim_end_matches(|c: char| !c.is_alphanumeric()).to_lowercase().split_whitespace().collect()
    };
    let text = clean(text);
    let wanted = ["打开我的", "打开", "启动", "open"].iter().find_map(|p| text.strip_prefix(p)).unwrap_or(&text);
    tools.iter().find(|t| !wanted.is_empty() && clean(&t.name) == wanted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(id: &str, name: &str) -> SavedTool {
        let request = RenderRequest {
            id: id.into(),
            mode: crate::llm::UiMode::Panel,
            code: String::new(),
            script: None,
            duration: None,
            title: None,
            ask: false,
        };
        SavedTool { name: name.into(), description: String::new(), request }
    }

    #[test]
    fn only_exact_sentences_open_directly() {
        let tools = [tool("pomodoro", "番茄钟"), tool("todo", "Todo 清单")];
        for yes in ["番茄钟", "打开番茄钟", "打开番茄钟。", "打开我的番茄钟", " 启动番茄钟！"] {
            assert_eq!(match_direct(yes, &tools).map(|t| t.request.id.as_str()), Some("pomodoro"), "{yes}");
        }
        assert_eq!(match_direct("打开todo清单", &tools).unwrap().request.id, "todo");
        for no in ["打开", "", "番茄钟是什么", "打开番茄钟并设成 50 分钟", "关掉番茄钟", "番茄"] {
            assert!(match_direct(no, &tools).is_none(), "{no}");
        }
    }
}
