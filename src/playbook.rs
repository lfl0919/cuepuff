//! 用户的个人手册 playbook.md：用户自己写的「在这台电脑上怎么做事」，追加到系统提示末尾。
//! 在设置窗口的「个人手册」页编辑；包在 `<!-- -->` 里的内容不会发给模型。

use std::path::Path;

use serde::{Deserialize, Serialize};

/// 旧版本首次启动时生成的说明模板。没改过的模板在编辑页里按空白处理。
const OLD_TEMPLATE: &str = r#"<!--
这是你给 CuePuff 的个人手册。这里写的内容会附加到 Agent 的系统提示末尾，
教它在你的电脑上怎么做事。像这段说明一样包在注释符号里的内容不会发给模型。

修改后，在设置窗口点「保存」或重启程序即可生效（会让模型缓存失效一次）。

可以这样写，每条一行：
- 我常用的浏览器是 Chrome，不要用 Safari。
- 打开公司内网前先连 VPN：聚焦搜索 "EasyConnect"，点「连接」。
- 用 IntelliJ IDEA 打开项目：File → Open，项目都在 ~/work_space 下。
- 发微信消息前一定先让我确认。
-->
"#;

/// `playbook` 工具的参数
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PlaybookRequest {
    /// get / add / edit
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new: Option<String>,
}

/// 在原文上起草修改，返回新的全文。只加不覆盖，用户写的其他内容一个字都不动。
pub fn draft(current: &str, req: &PlaybookRequest) -> Result<String, String> {
    match req.action.as_str() {
        "add" => {
            let text = req.text.as_deref().map(str::trim).filter(|t| !t.is_empty()).ok_or("缺少 text")?;
            if current.contains(text) {
                return Err("手册里已经有这一条了".into());
            }
            let before = current.trim_end();
            Ok(if before.is_empty() { format!("{text}\n") } else { format!("{before}\n{text}\n") })
        }
        "edit" => {
            let old = req.old.as_deref().filter(|o| !o.trim().is_empty()).ok_or("缺少 old")?;
            let new = req.new.as_deref().unwrap_or_default();
            match current.matches(old).count() {
                1 => Ok(current.replacen(old, new, 1)),
                0 => Err("手册里没有这段原文，先用 get 查看".into()),
                n => Err(format!("这段原文出现了 {n} 次，请多写一些上下文")),
            }
        }
        other => Err(format!("不支持的 action：{other}")),
    }
}

/// 读取手册内容（去掉注释和空白），给系统提示用。没有有效内容时返回 None。
pub fn load(path: &Path) -> Option<String> {
    let content = strip_comments(&read(path)).trim().to_string();
    (!content.is_empty()).then_some(content)
}

/// 编辑页里显示的原文
pub fn load_for_edit(path: &Path) -> Result<String, String> {
    match std::fs::read_to_string(path) {
        Ok(text) if text == OLD_TEMPLATE => Ok(String::new()),
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(format!("读取个人手册失败：{e}")),
    }
}

/// 先写临时文件再替换，写到一半出错也不会损坏原来的手册
pub fn save(path: &Path, text: &str) -> Result<(), String> {
    let tmp = path.with_extension("md.tmp");
    std::fs::write(&tmp, text)
        .and_then(|()| std::fs::rename(&tmp, path))
        .map_err(|e| format!("保存个人手册失败：{e}"))
}

fn read(path: &Path) -> String {
    match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("读取 {} 失败: {e}", path.display());
            }
            String::new()
        }
    }
}

/// 去掉 HTML 注释 `<!-- ... -->`；未闭合的注释视为到文件末尾
fn strip_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        match rest[start + 4..].find("-->") {
            Some(end) => rest = &rest[start + 4 + end + 3..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drafts_never_touch_other_lines() {
        let req = |action: &str, text: &str, old: &str, new: &str| {
            let some = |s: &str| (!s.is_empty()).then(|| s.to_string());
            PlaybookRequest { action: action.into(), text: some(text), old: some(old), new: some(new) }
        };
        let text = "- 用 Chrome\n<!-- 备忘 -->\n\n";
        let added = draft(text, &req("add", "- 发消息前确认", "", "")).unwrap();
        assert_eq!(added, "- 用 Chrome\n<!-- 备忘 -->\n- 发消息前确认\n");
        assert!(draft(&added, &req("add", "- 发消息前确认", "", "")).is_err(), "不重复添加");
        assert_eq!(draft("", &req("add", "- 一", "", "")).unwrap(), "- 一\n");
        assert_eq!(draft(text, &req("edit", "", "Chrome", "Edge")).unwrap(), text.replace("Chrome", "Edge"));
        assert!(draft(text, &req("edit", "", "没有的", "x")).is_err());
        assert!(draft("a a", &req("edit", "", "a", "b")).is_err());
    }

    #[test]
    fn save_and_load() {
        let path = std::env::temp_dir().join(format!("desk-agent-playbook-{}.md", std::process::id()));
        std::fs::remove_file(&path).ok();
        // 还没有手册、只有旧模板：编辑页都显示空白，也不发给模型
        assert_eq!(load_for_edit(&path).unwrap(), "");
        assert_eq!(load(&path), None);
        std::fs::write(&path, OLD_TEMPLATE).unwrap();
        assert_eq!(load_for_edit(&path).unwrap(), "");
        assert_eq!(load(&path), None);
        // 改过的内容原样显示，注释也保留
        let text = "<!-- 备忘 -->\n- 用 Chrome\n\n";
        save(&path, text).unwrap();
        assert_eq!(load_for_edit(&path).unwrap(), text);
        assert_eq!(load(&path).as_deref(), Some("- 用 Chrome"));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn keeps_text_outside_comments() {
        let text = "<!-- 说明 -->\n- 用 Chrome\n<!-- 另一段\n多行 -->\n- 发消息前确认\n<!-- 未闭合";
        assert_eq!(strip_comments(text).trim(), "- 用 Chrome\n\n- 发消息前确认");
    }
}
