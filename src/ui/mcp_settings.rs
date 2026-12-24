//! 设置窗口的 MCP 页：列出、新增、修改、删除、测试连接。直接读写数据库，保存即生效。

use std::collections::BTreeMap;

use slint::{ModelRc, SharedString, VecModel};

use super::{App, Command, post};
use crate::{McpItem, SettingsWindow};
use crate::mcp::{self, ServerConfig, StoredServer, Transport};

impl App {
    /// 刷新服务列表；`select` 为要选中的服务名（None 表示新增状态）
    pub(super) fn mcp_refresh(&self, w: &SettingsWindow, select: Option<&str>) {
        let servers = self.store.list_mcp_servers().unwrap_or_else(|e| {
            tracing::error!("读取 MCP 配置失败: {e:#}");
            Vec::new()
        });
        let items: Vec<McpItem> = servers
            .iter()
            .map(|s| {
                let tools = s.tools.as_ref().map_or("未获取工具".to_string(), |t| format!("{} 个工具", t.len()));
                let detail = match s.config.description.trim() {
                    "" => tools,
                    d => format!("{tools} · {d}"),
                };
                McpItem { name: s.config.name.clone().into(), detail: detail.into(), enabled: s.config.enabled }
            })
            .collect();
        w.set_mcp_items(ModelRc::new(VecModel::from(items)));
        let index = select.and_then(|n| servers.iter().position(|s| s.config.name == n));
        *self.mcp_names.borrow_mut() = servers.iter().map(|s| s.config.name.clone()).collect();
        match index {
            Some(i) => {
                w.set_mcp_index(i as i32);
                fill_form(w, &servers[i]);
            }
            None => {
                w.set_mcp_index(-1);
                clear_form(w);
            }
        }
    }

    fn mcp_selected_name(&self, w: &SettingsWindow) -> Option<String> {
        let i = usize::try_from(w.get_mcp_index()).ok()?;
        self.mcp_names.borrow().get(i).cloned()
    }

    fn mcp_select(&self, index: i32) {
        let settings = self.settings.borrow();
        let Some(w) = settings.as_ref() else { return };
        let name = usize::try_from(index).ok().and_then(|i| self.mcp_names.borrow().get(i).cloned());
        match name.and_then(|n| self.store.get_mcp_server(&n).ok().flatten()) {
            Some(s) => fill_form(w, &s),
            None => clear_form(w),
        }
    }

    fn mcp_new(&self) {
        if let Some(w) = self.settings.borrow().as_ref() {
            w.set_mcp_index(-1);
            clear_form(w);
            super::settings::set_status(w, "填写新服务的信息，然后点「保存此服务」", true);
        }
    }

    fn mcp_delete(&self) {
        let settings = self.settings.borrow();
        let Some(w) = settings.as_ref() else { return };
        let Some(name) = self.mcp_selected_name(w) else { return };
        match self.store.delete_mcp_server(&name) {
            Ok(_) => {
                let _ = self.cmd_tx.send(Command::McpChanged { name: name.clone() });
                self.mcp_refresh(w, None);
                super::settings::set_status(w, &format!("已删除 {name}"), true);
            }
            Err(e) => super::settings::set_status(w, &format!("删除失败：{e:#}"), false),
        }
    }

    fn mcp_save(&self) {
        let settings = self.settings.borrow();
        let Some(w) = settings.as_ref() else { return };
        let config = match form_to_config(w) {
            Ok(c) => c,
            Err(e) => return super::settings::set_status(w, &e, false),
        };
        let selected = self.mcp_selected_name(w);
        // 新增或改名时，不能和其他服务重名
        if selected.as_deref() != Some(config.name.as_str())
            && matches!(self.store.get_mcp_server(&config.name), Ok(Some(_)))
        {
            return super::settings::set_status(w, &format!("已经有名为 {} 的服务", config.name), false);
        }
        if let Some(old) = &selected
            && old != &config.name
        {
            let _ = self.store.delete_mcp_server(old);
            let _ = self.cmd_tx.send(Command::McpChanged { name: old.clone() });
        }
        match self.store.upsert_mcp_server(&config) {
            Ok(()) => {
                let _ = self.cmd_tx.send(Command::McpChanged { name: config.name.clone() });
                self.mcp_refresh(w, Some(&config.name));
                super::settings::set_status(w, &format!("已保存 {}，用到时会自动连接", config.name), true);
            }
            Err(e) => super::settings::set_status(w, &format!("保存失败：{e:#}"), false),
        }
    }

    fn mcp_test(&self) {
        let settings = self.settings.borrow();
        let Some(w) = settings.as_ref() else { return };
        let config = match form_to_config(w) {
            Ok(c) => c,
            Err(e) => return super::settings::set_status(w, &e, false),
        };
        w.set_busy(true);
        super::settings::set_status(w, &format!("正在连接 {}…", config.name), true);
        self.runtime.spawn(async move {
            let result = mcp::probe(&config).await;
            post(move |app| {
                let settings = app.settings.borrow();
                let Some(w) = settings.as_ref() else { return };
                w.set_busy(false);
                match result {
                    Ok(tools) => {
                        // 已保存且连接方式没变时，顺便更新工具缓存
                        let saved = matches!(app.store.get_mcp_server(&config.name),
                            Ok(Some(s)) if s.config.transport == config.transport);
                        if saved {
                            let _ = app.store.save_mcp_tools(&config.name, &tools);
                            app.mcp_refresh(w, Some(&config.name));
                        } else {
                            w.set_mcp_tools(tool_names(Some(&tools)).into());
                        }
                        let hint = if saved { "" } else { "（还没保存）" };
                        super::settings::set_status(w, &format!("连接成功，共 {} 个工具{hint}", tools.len()), true);
                    }
                    Err(e) => super::settings::set_status(w, &format!("连接失败：{e:#}"), false),
                }
            });
        });
    }
}

pub(super) fn wire(w: &SettingsWindow) {
    w.on_mcp_select(|i| post(move |app| app.mcp_select(i)));
    w.on_mcp_new(|| post(|app| app.mcp_new()));
    w.on_mcp_delete(|| post(|app| app.mcp_delete()));
    w.on_mcp_save(|| post(|app| app.mcp_save()));
    w.on_mcp_test(|| post(|app| app.mcp_test()));
}

fn fill_form(w: &SettingsWindow, s: &StoredServer) {
    let c = &s.config;
    w.set_mcp_name(c.name.clone().into());
    w.set_mcp_desc(c.description.clone().into());
    w.set_mcp_idle(c.idle_minutes.to_string().into());
    w.set_mcp_enabled(c.enabled);
    w.set_mcp_confirm(c.always_confirm);
    w.set_mcp_command("".into());
    w.set_mcp_args("".into());
    w.set_mcp_env("".into());
    w.set_mcp_url("".into());
    w.set_mcp_headers("".into());
    match &c.transport {
        Transport::Stdio { command, args, env } => {
            w.set_mcp_kind(0);
            w.set_mcp_command(command.clone().into());
            w.set_mcp_args(args.join("\n").into());
            w.set_mcp_env(env.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("\n").into());
        }
        Transport::Http { url, headers } => {
            w.set_mcp_kind(1);
            w.set_mcp_url(url.clone().into());
            w.set_mcp_headers(headers.iter().map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>().join("\n").into());
        }
    }
    w.set_mcp_tools(tool_names(s.tools.as_deref()).into());
}

fn clear_form(w: &SettingsWindow) {
    for set in [
        SettingsWindow::set_mcp_name,
        SettingsWindow::set_mcp_desc,
        SettingsWindow::set_mcp_command,
        SettingsWindow::set_mcp_args,
        SettingsWindow::set_mcp_env,
        SettingsWindow::set_mcp_url,
        SettingsWindow::set_mcp_headers,
    ] {
        set(w, "".into());
    }
    w.set_mcp_kind(0);
    w.set_mcp_idle(mcp::DEFAULT_IDLE_MINUTES.to_string().into());
    w.set_mcp_enabled(true);
    w.set_mcp_confirm(false);
    w.set_mcp_tools("".into());
}

fn tool_names(tools: Option<&[mcp::ToolInfo]>) -> String {
    match tools {
        None => "尚未获取（第一次用到或点「测试连接」时获取）".into(),
        Some([]) => "没有工具".into(),
        Some(t) => t.iter().map(|t| t.name.as_str()).collect::<Vec<_>>().join("、"),
    }
}

/// 表单 → 配置
fn form_to_config(w: &SettingsWindow) -> Result<ServerConfig, String> {
    fn lines(text: SharedString) -> Vec<String> {
        text.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect()
    }
    fn pairs(text: SharedString, sep: char, what: &str) -> Result<BTreeMap<String, String>, String> {
        lines(text)
            .into_iter()
            .map(|l| match l.split_once(sep) {
                Some((k, v)) if !k.trim().is_empty() => Ok((k.trim().to_string(), v.trim().to_string())),
                _ => Err(format!("{what}格式不对：「{l}」")),
            })
            .collect()
    }

    let transport = if w.get_mcp_kind() == 0 {
        Transport::Stdio {
            command: w.get_mcp_command().trim().to_string(),
            args: lines(w.get_mcp_args()),
            env: pairs(w.get_mcp_env(), '=', "环境变量")?,
        }
    } else {
        Transport::Http { url: w.get_mcp_url().trim().to_string(), headers: pairs(w.get_mcp_headers(), ':', "请求头")? }
    };
    let idle: u32 = w.get_mcp_idle().trim().parse().map_err(|_| "「闲置断开」需要填写分钟数".to_string())?;
    let config = ServerConfig {
        name: w.get_mcp_name().trim().to_string(),
        description: w.get_mcp_desc().trim().to_string(),
        transport,
        enabled: w.get_mcp_enabled(),
        idle_minutes: idle.clamp(1, 24 * 60),
        always_confirm: w.get_mcp_confirm(),
    };
    config.validate()?;
    Ok(config)
}
