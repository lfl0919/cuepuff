//! Agent 循环：截图 → 模型决策 → 执行动作 → …… 直到模型给出一句话结果（需求 §3、§6）。
//!
//! 历史严格只追加。中断或出错时补一条 assistant 消息 / 工具结果，保证历史始终合法。

mod prompt;
mod talk;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::Local;
use serde_json::Value;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

pub use talk::Talk;

use crate::a11y;
use crate::canvas::{Answer, Operated, PanelRequest};
use crate::computer::{self, Computer};
use crate::playbook::{self, PlaybookRequest};
use crate::config::{Config, CoordMode};
use crate::llm::{self, UiMode, Call, McpManageRequest, Provider, RenderRequest, SettingsRequest, ToolCall, ToolOutput, Usage};
use crate::mcp::{self, McpManager};
use crate::media::{self, Media, MediaRequest, WindowRequest};
use crate::schedule::{Schedule, ScheduleRequest};
use crate::store::{Store, TaskStatus};
use crate::toolbox::{SavedTool, ToolboxRequest};

/// Agent 发给界面的事件
pub enum UiEvent {
    /// 需要用户确认危险操作；用户的选择通过 reply 回传
    Confirm { message: String, reply: oneshot::Sender<bool> },
    /// 绘制界面；编译结果（成功或给模型看的错误）通过 reply 回传
    Render { request: RenderRequest, op: RenderOp, reply: oneshot::Sender<Result<(), String>> },
    /// 打开、读取或填写设置（由界面线程处理）；给模型看的结果或错误通过 reply 回传
    Settings { request: SettingsRequest, reply: oneshot::Sender<Result<String, String>> },
    /// 展示图片或视频；真正显示出来（或失败）后回复
    Show { id: Option<String>, title: String, media: Media, muted: bool, reply: oneshot::Sender<Result<String, String>> },
    /// 调整正在展示的窗口
    Window { request: WindowRequest, reply: oneshot::Sender<Result<String, String>> },
    /// 直接操作自己画的界面，不经过用户的鼠标键盘
    Operate { request: PanelRequest, reply: oneshot::Sender<Result<Operated, String>> },
    /// 询问屏幕上正在展示什么；没有时为空
    Stage { reply: oneshot::Sender<String> },
    /// 查看个人手册，或起草修改
    Playbook { request: PlaybookRequest, reply: oneshot::Sender<Result<String, String>> },
    /// 定时到点了，但 Agent 还没准备好：先显示这句提醒
    Due { title: String },
    /// 用户的插话没赶上这个任务，结束后当作新指令执行
    Unheard { text: String },
    /// 任务结束
    Finished { text: String, ok: bool },
}

pub enum RenderOp {
    /// 只编译检查，不显示
    Check,
    Show,
    /// 显示并等用户选择；界面被关掉时发送端直接丢弃
    Ask(oneshot::Sender<Answer>),
}

/// render_ui 编译失败后允许模型自动修正的次数（需求 §4.1）
const MAX_RENDER_RETRIES: u32 = 3;
/// 同时存在的定时数量上限
const MAX_SCHEDULES: usize = 100;

pub struct Agent {
    cfg: Config,
    /// 组装好的系统提示（启动和保存设置时生成，期间保持不变以命中缓存）
    system_prompt: String,
    playbook_file: PathBuf,
    provider: Box<dyn Provider>,
    provider_id: String,
    /// 模型配置无效时的原因；此时不执行任务，只提示用户去设置
    config_error: Option<String>,
    store: Store,
    computer: Computer,
    history: Vec<Value>,
    summary: Option<String>,
    /// 最近一次请求的实际上下文大小（来自 usage），没有时用估算
    last_context_tokens: Option<u64>,
    /// 本任务中 render_ui 连续编译失败的次数
    render_failures: u32,
    /// 模型在本任务中请求了压缩上下文（任务结束后执行）
    compact_requested: bool,
    /// MCP 连接（按需连接，闲置断开）
    mcp: McpManager,
    /// 任务开始时用户正在用的前台应用
    task_start_app: Option<String>,
    /// 任务中临时切换过前台：任务结束后切回这个应用
    restore_app: Option<String>,
    /// 正在执行的指令原文（设定时要一起记下来）
    instruction: String,
    /// 定时任务提前叫醒构思，工具调用和结果要等到这个时刻
    act_after: Option<Instant>,
    /// 定时任务是否已经准备好（在等约定时间）
    ready: Arc<AtomicBool>,
    /// 每个界面最近一次给模型看的画面大小，用来换算坐标
    panel_sizes: HashMap<String, (u32, u32)>,
    /// 已经交给界面、还没开始执行的定时
    dispatched: HashSet<i64>,
}

enum Outcome {
    Done(String),
    Failed(String),
    Cancelled,
}

impl Agent {
    pub fn new(cfg: Config, store: Store, playbook_file: PathBuf) -> Result<Self> {
        // 模型没配好也要能启动：先用占位实现，执行任务时提示用户去设置
        let (provider, config_error) = match llm::build(&cfg.llm) {
            Ok(p) => (p, None),
            Err(e) => {
                tracing::warn!("模型配置无效: {e:#}");
                (llm::placeholder(), Some(format!("{e:#}")))
            }
        };
        let provider_id = provider.id();
        let active = store.load_active(&provider_id)?;
        tracing::info!(
            "已恢复对话：{} 条消息，摘要 {}",
            active.messages.len(),
            if active.summary.is_some() { "有" } else { "无" }
        );
        let stale = store.mark_stale_tasks()?;
        let system_prompt = prompt::build_system_prompt(
            playbook::load(&playbook_file).as_deref(),
            mcp_catalog(&store).as_deref(),
            tool_catalog(&store).as_deref(),
        );
        let mut agent = Self {
            system_prompt,
            playbook_file,
            computer: Computer::new(cfg.agent.screenshot_max_edge, cfg.llm.coord_mode),
            cfg,
            provider,
            provider_id,
            config_error,
            store,
            history: active.messages,
            summary: active.summary,
            last_context_tokens: None,
            render_failures: 0,
            compact_requested: false,
            mcp: McpManager::default(),
            task_start_app: None,
            restore_app: None,
            instruction: String::new(),
            act_after: None,
            ready: Arc::default(),
            panel_sizes: HashMap::new(),
            dispatched: HashSet::new(),
        };
        if stale > 0 {
            agent.repair_interrupted()?;
        }
        Ok(agent)
    }

    /// 上次程序在任务中途退出时，历史可能停在未回复的工具调用上。
    /// 只追加地补上工具结果和一条 assistant 消息，让历史重新合法。
    fn repair_interrupted(&mut self) -> Result<()> {
        let Some(last) = self.history.last() else {
            return Ok(());
        };
        let pending = if last["role"] == "assistant" { self.provider.pending_calls(last) } else { vec![] };
        if last["role"] == "assistant" && pending.is_empty() {
            return Ok(());
        }
        tracing::warn!("上次任务被中断，补齐历史（{} 个未完成的调用）", pending.len());
        let results: Vec<_> = pending
            .into_iter()
            .map(|id| (id, ToolOutput::Error("程序被关闭，任务中断".into())))
            .collect();
        for m in self.provider.tool_results(&results) {
            self.append(None, m)?;
        }
        self.append(None, self.provider.assistant_message("（程序被关闭，上一个任务已中断）"))
    }

    /// 模型配置是否有效
    pub fn config_error(&self) -> Option<&str> {
        self.config_error.as_deref()
    }

    /// 应用新配置（设置窗口保存时调用）。模型配置无效时返回错误，保持原配置不变。
    /// 换了模型时，对话切换为该模型自己的历史（与启动时的规则一致）。
    pub fn reload(&mut self, cfg: Config) -> Result<()> {
        let provider = llm::build(&cfg.llm)?;
        let provider_id = provider.id();
        if provider_id != self.provider_id {
            let active = self.store.load_active(&provider_id)?;
            tracing::info!("切换模型 {} → {provider_id}，恢复 {} 条消息", self.provider_id, active.messages.len());
            self.history = active.messages;
            self.summary = active.summary;
            self.last_context_tokens = None;
        }
        self.provider = provider;
        self.provider_id = provider_id;
        self.config_error = None;
        self.computer = Computer::new(cfg.agent.screenshot_max_edge, cfg.llm.coord_mode);
        self.cfg = cfg;
        // 重新读取 playbook.md 和 MCP 服务清单（用户可能刚改过）
        self.rebuild_system_prompt();
        Ok(())
    }

    /// 执行一条用户指令
    pub async fn run(
        &mut self,
        instruction: &str,
        input_kind: &str,
        cancel: CancellationToken,
        mut talk: Talk,
        ui: impl Fn(UiEvent),
    ) {
        if let Some(e) = &self.config_error {
            ui(UiEvent::Finished { text: format!("还没配置好模型（{e}），请在菜单栏图标的「设置」里填写"), ok: false });
            return;
        }
        if is_compact_command(instruction) {
            self.run_compact(instruction, input_kind, &cancel, &ui).await;
            return;
        }
        if let Err(e) = self.maybe_compact().await {
            tracing::warn!("压缩失败，继续使用完整历史: {e:#}");
        }

        let task_id = match self.store.create_task(instruction, input_kind) {
            Ok(id) => id,
            Err(e) => {
                ui(UiEvent::Finished { text: format!("内部错误：{e}"), ok: false });
                return;
            }
        };

        self.instruction = instruction.to_string();
        let mut usage = Usage::default();
        let mut steps = 0u32;
        self.render_failures = 0;
        self.compact_requested = false;
        self.restore_app = None;
        self.task_start_app = tokio::task::spawn_blocking(a11y::frontmost_app).await.ok().flatten();
        let outcome = self
            .run_steps(task_id, instruction, &cancel, &mut talk, &ui, &mut usage, &mut steps)
            .await
            .unwrap_or_else(|e| Outcome::Failed(format!("出错了：{e:#}")));

        let (mut status, mut text, mut ok) = match outcome {
            Outcome::Done(t) => (TaskStatus::Done, t, true),
            Outcome::Failed(t) => (TaskStatus::Failed, t, false),
            Outcome::Cancelled => (TaskStatus::Cancelled, "已停止".to_string(), false),
        };
        // 任务中为了用鼠标键盘临时切换过前台：切回用户原来的应用
        if let Some(app) = self.restore_app.take() {
            tracing::info!("任务结束，切回「{app}」");
            let _ = tokio::task::spawn_blocking(move || a11y::activate(&app)).await;
        }
        // 模型在本次任务中调用了 compact_context：任务结束后再压缩，不在任务中途清掉上下文
        if self.compact_requested && ok {
            (status, text, ok) = self.compact_with_report(&cancel).await;
        }
        if let Err(e) = self.store.finish_task(task_id, status, &text, steps, &usage) {
            tracing::error!("写入任务结果失败: {e:#}");
        }
        self.wait_until_due(&cancel).await;
        let unheard = talk.close().join("\n");
        if !unheard.is_empty() && !cancel.is_cancelled() {
            ui(UiEvent::Unheard { text: unheard });
        }
        ui(UiEvent::Finished { text, ok });
    }

    /// 执行到点的定时。模型不可用时也要让用户看到提醒。
    pub async fn run_scheduled(
        &mut self,
        schedule: &Schedule,
        cancel: CancellationToken,
        talk: Talk,
        ui: impl Fn(UiEvent),
    ) {
        self.dispatched.remove(&schedule.id);
        // 先推进再执行：执行中崩溃也不会反复触发
        if let Err(e) = self.store.advance_schedule(schedule) {
            tracing::error!("更新定时失败: {e:#}");
        }
        let now = Local::now();
        let wait = (schedule.due - now).to_std().unwrap_or_default();
        self.act_after = Some(Instant::now() + wait);
        self.ready = Arc::default();
        let fallback = |ev| match ev {
            UiEvent::Finished { text, ok: false } if !cancel.is_cancelled() => {
                tracing::warn!("定时任务没有完成，改用文字提醒: {text}");
                ui(UiEvent::Finished { text: schedule.title.clone(), ok: true });
            }
            ev => ui(ev),
        };
        if self.config_error.is_some() {
            self.wait_until_due(&cancel).await;
        }
        let (due, ready) = (self.act_after, self.ready.clone());
        // 到点时还没准备好：先把文字提醒准时显示出来，画面随后补上
        let on_time = async {
            wait_until(due, &cancel).await;
            if !ready.load(Ordering::Relaxed) && !cancel.is_cancelled() {
                ui(UiEvent::Due { title: schedule.title.clone() });
            }
            std::future::pending::<()>().await;
        };
        let message = schedule.wake_message(now);
        tokio::select! {
            () = self.run(&message, "schedule", cancel.clone(), talk, &fallback) => {}
            () = on_time => {}
        }
        self.act_after = None;
    }

    /// 定时任务已经准备好，等到约定时间；普通任务立即返回
    fn wait_until_due(&self, cancel: &CancellationToken) -> impl Future<Output = ()> + Send + use<> {
        let (due, cancel) = (self.act_after, cancel.clone());
        if due.is_some() {
            self.ready.store(true, Ordering::Relaxed);
        }
        // 不借用 self：数据库连接不能跨线程共享
        async move { wait_until(due, &cancel).await }
    }

    /// 离最近一次叫醒还有多久；没有定时时返回 None
    pub fn next_wake(&self) -> Option<Duration> {
        let list = self.store.pending_schedules().inspect_err(|e| tracing::error!("读取定时失败: {e:#}")).ok()?;
        let wake = list.iter().filter(|s| !self.dispatched.contains(&s.id)).map(Schedule::wake_at).min()?;
        Some((wake - Local::now()).to_std().unwrap_or_default())
    }

    /// 取出该叫醒的定时（每个只取一次，直到 `run_scheduled`）
    pub fn take_due(&mut self) -> Vec<Schedule> {
        let now = Local::now();
        let mut due = self.store.pending_schedules().unwrap_or_default();
        due.retain(|s| s.wake_at() <= now && !self.dispatched.contains(&s.id));
        self.dispatched.extend(due.iter().map(|s| s.id));
        due
    }

    fn schedule(&self, req: &ScheduleRequest) -> ToolOutput {
        let run = || -> Result<String, String> {
            match req.action.as_str() {
                "create" => {
                    let (due, repeat) = req.parse_create(Local::now())?;
                    let (title, note) = (req.title.as_deref().unwrap_or_default(), req.note.as_deref().unwrap_or_default());
                    if self.store.pending_schedules().map_err(|e| e.to_string())?.len() >= MAX_SCHEDULES {
                        return Err(format!("定时太多了（最多 {MAX_SCHEDULES} 个），先取消一些"));
                    }
                    let s = self.store.add_schedule(due, repeat, title.trim(), note.trim(), &self.instruction).map_err(|e| e.to_string())?;
                    Ok(format!("已设定 {}", s.describe()))
                }
                "list" => {
                    let list = self.store.pending_schedules().map_err(|e| e.to_string())?;
                    if list.is_empty() {
                        return Ok("没有还没到点的定时".into());
                    }
                    Ok(list.iter().map(Schedule::describe).collect::<Vec<_>>().join("\n"))
                }
                "cancel" => {
                    let id = req.id.ok_or("缺少 id，先用 list 查看")?;
                    match self.store.cancel_schedule(id).map_err(|e| e.to_string())? {
                        true => Ok(format!("已取消 #{id}")),
                        false => Err(format!("没有编号 {id} 的定时")),
                    }
                }
                other => Err(format!("不支持的 action：{other}")),
            }
        };
        run().map_or_else(ToolOutput::Error, ToolOutput::Text)
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_steps(
        &mut self,
        task_id: i64,
        instruction: &str,
        cancel: &CancellationToken,
        talk: &mut Talk,
        ui: &impl Fn(UiEvent),
        usage: &mut Usage,
        steps: &mut u32,
    ) -> Result<Outcome> {
        // 告诉模型屏幕上现在有什么：用户说「这张图小一点」时知道指的是谁，也能看到用户自己挪过的结果
        let stage = ask_ui(ui, |reply| UiEvent::Stage { reply }).await.unwrap_or_default();
        let user_text = self.compose_user_text(instruction, &stage);
        let msg = self.provider.user_message(&user_text);
        self.append(Some(task_id), msg)?;

        let mut seq = 0u32;
        while *steps < self.cfg.agent.max_steps {
            *steps += 1;

            let turn = tokio::select! {
                // 思考到一半用户插话：放弃这次回答，带上新的话重新想
                text = talk.heard() => {
                    self.interject(task_id, &[text])?;
                    continue;
                }
                _ = cancel.cancelled() => {
                    self.append(Some(task_id), self.provider.assistant_message("（用户中断了这个任务）"))?;
                    return Ok(Outcome::Cancelled);
                }
                r = self.provider.step(&self.system_prompt, &self.history) => match r {
                    Ok(t) => t,
                    Err(e) => {
                        self.append(Some(task_id), self.provider.assistant_message("（调用模型失败，任务中止）"))?;
                        return Ok(Outcome::Failed(format!("模型调用失败：{e:#}")));
                    }
                },
            };
            *usage += turn.usage;
            let ctx = turn.usage.input_tokens + turn.usage.cache_read_tokens + turn.usage.cache_write_tokens;
            if ctx > 0 {
                self.last_context_tokens = Some(ctx + turn.usage.output_tokens);
            }
            self.append(Some(task_id), turn.assistant)?;

            if turn.calls.is_empty() {
                // 刚要收尾时用户开口了：听完再决定是否真的结束
                let said = talk.pause(cancel).await;
                if !said.is_empty() && !cancel.is_cancelled() {
                    self.interject(task_id, &said)?;
                    continue;
                }
                let text = turn.text.trim();
                return Ok(Outcome::Done(if text.is_empty() { "已完成".into() } else { text.into() }));
            }

            let mut results = Vec::with_capacity(turn.calls.len());
            let mut cancelled = false;
            let mut said = Vec::new();
            for Call { id, call } in turn.calls {
                seq += 1;
                if cancelled || cancel.is_cancelled() {
                    cancelled = true;
                    results.push((id, ToolOutput::Error("用户中断了任务".into())));
                    continue;
                }
                said.extend(talk.pause(cancel).await);
                if !said.is_empty() {
                    results.push((id, ToolOutput::Error("用户插话了，这一步没有执行".into())));
                    continue;
                }
                let started = Instant::now();
                let (output, confirmed) = self.execute(&call, cancel, ui).await;
                if matches!(confirmed, Some(false)) && cancel.is_cancelled() {
                    cancelled = true;
                }
                let error = match &output {
                    ToolOutput::Error(e) => Some(e.as_str()),
                    _ => None,
                };
                self.store.record_action(
                    task_id,
                    seq,
                    &serde_json::to_value(&call)?,
                    started.elapsed().as_millis() as u64,
                    confirmed,
                    error,
                )?;
                results.push((id, output));
            }
            for m in self.provider.tool_results(&results) {
                self.append(Some(task_id), m)?;
            }
            if cancelled {
                self.append(Some(task_id), self.provider.assistant_message("（用户中断了这个任务）"))?;
                return Ok(Outcome::Cancelled);
            }
            if !said.is_empty() {
                self.interject(task_id, &said)?;
                continue;
            }
            tokio::time::sleep(Duration::from_millis(self.cfg.agent.settle_ms)).await;
        }

        self.append(Some(task_id), self.provider.assistant_message("（步数已用完，任务中止）"))?;
        Ok(Outcome::Failed(format!("超过最大步数 {}，任务未完成", self.cfg.agent.max_steps)))
    }

    /// 把用户的插话加进对话
    fn interject(&mut self, task_id: i64, said: &[String]) -> Result<()> {
        let text = said.join("\n");
        tracing::info!("用户插话: {text}");
        // 之后设定提醒时，这句话也是「用户原话」的一部分
        self.instruction.push_str(&format!("\n（中途补充）{text}"));
        let now = Local::now().format("%H:%M");
        self.append(Some(task_id), self.provider.user_message(&format!("[{now}]\n【用户插话】{text}")))
    }

    /// 执行一个工具调用；返回结果，以及（仅确认类）用户的选择
    async fn execute(
        &mut self,
        call: &ToolCall,
        cancel: &CancellationToken,
        ui: &impl Fn(UiEvent),
    ) -> (ToolOutput, Option<bool>) {
        // 定时任务：到约定时间才动手。画界面的先编译检查，有错趁早改
        if self.act_after.is_some_and(|t| t > Instant::now()) {
            if let ToolCall::RenderUi(request) = call
                && let Err(e) = Self::render(request, RenderOp::Check, ui).await
            {
                return (self.render_failed(&e), None);
            }
            self.wait_until_due(cancel).await;
            if cancel.is_cancelled() {
                return (ToolOutput::Error("用户中断了任务".into()), None);
            }
        }
        match call {
            ToolCall::Computer(action) => {
                let action = action.clone();
                let mut computer = std::mem::replace(
                    &mut self.computer,
                    Computer::new(self.cfg.agent.screenshot_max_edge, self.cfg.llm.coord_mode),
                );
                let (computer, result) = tokio::task::spawn_blocking(move || {
                    let r = computer.execute(&action);
                    (computer, r)
                })
                .await
                .expect("computer 线程崩溃");
                self.computer = computer;
                (result.unwrap_or_else(|e| ToolOutput::Error(format!("{e:#}"))), None)
            }
            ToolCall::RequestConfirmation { message } => {
                let (tx, rx) = oneshot::channel();
                ui(UiEvent::Confirm { message: message.clone(), reply: tx });
                let approved = tokio::select! {
                    _ = cancel.cancelled() => false,
                    r = rx => r.unwrap_or(false),
                };
                let text = if approved { "用户已同意，继续执行" } else { "用户拒绝了，请停止该操作并告知用户" };
                (ToolOutput::Text(text.into()), Some(approved))
            }
            ToolCall::RenderUi(request) => {
                let (tx, rx) = oneshot::channel();
                let op = if request.ask { RenderOp::Ask(tx) } else { RenderOp::Show };
                if let Err(e) = Self::render(request, op, ui).await {
                    return (self.render_failed(&e), None);
                }
                self.render_failures = 0;
                if !request.ask {
                    // 放在结果里比只写在系统提示里管用：正好在模型决定下一步之前
                    let hint = match request.mode {
                        UiMode::Overlay => "",
                        UiMode::Panel => {
                            "。要看效果用 panel，不要截整个屏幕。除非用户说过要留着，否则不要存进工具箱，可以在回复里问一句"
                        }
                    };
                    return (ToolOutput::Text(format!("界面「{}」已显示{hint}", request.id)), None);
                }
                let answer = tokio::select! {
                    () = cancel.cancelled() => return (ToolOutput::Error("用户中断了任务".into()), None),
                    a = rx => a.ok(),
                };
                (ToolOutput::Text(answer_text(answer)), None)
            }
            ToolCall::CompactContext => {
                self.compact_requested = true;
                let text = "已安排：本次回复结束后由程序压缩上下文。不要再调用其他工具，用一句话告诉用户马上压缩。";
                (ToolOutput::Text(text.into()), None)
            }
            ToolCall::McpListTools { server, refresh } => {
                let output = match mcp::load(&self.store, server) {
                    Err(e) => ToolOutput::Error(format!("{e:#}")),
                    Ok(stored) => match self.mcp.list_tools(&stored, *refresh).await {
                        Ok((tools, fetched)) => {
                            if fetched && let Err(e) = self.store.save_mcp_tools(server, &tools) {
                                tracing::warn!("缓存 MCP 工具列表失败: {e:#}");
                            }
                            ToolOutput::Text(mcp_tools_text(server, &tools))
                        }
                        Err(e) => ToolOutput::Error(format!("{e:#}")),
                    },
                };
                (output, None)
            }
            ToolCall::McpCall { server, tool_name, arguments } => {
                self.mcp_call(server, tool_name, arguments.clone(), cancel, ui).await
            }
            ToolCall::McpManage(req) => self.mcp_manage(req, cancel, ui).await,
            ToolCall::Media { request } => {
                let output = tokio::select! {
                    () = cancel.cancelled() => ToolOutput::Error("用户中断了任务".into()),
                    r = Self::media(request, ui) => r.map_or_else(ToolOutput::Error, ToolOutput::Text),
                };
                (output, None)
            }
            ToolCall::Window { request } => {
                let result = ask_ui(ui, |reply| UiEvent::Window { request: request.clone(), reply }).await;
                (result.and_then(|r| r).map_or_else(ToolOutput::Error, ToolOutput::Text), None)
            }
            ToolCall::Panel { request } => {
                let output = tokio::select! {
                    () = cancel.cancelled() => ToolOutput::Error("用户中断了任务".into()),
                    r = Self::panel(request.clone(), self.panel_sizes.get(&request.id).copied(), self.cfg.llm.coord_mode, ui) => {
                        match r {
                            Err(e) => ToolOutput::Error(e),
                            Ok(done) => self.panel_output(&request.id, done),
                        }
                    }
                };
                (output, None)
            }
            ToolCall::Toolbox { request } => {
                (self.toolbox(request, ui).await.map_or_else(ToolOutput::Error, ToolOutput::Text), None)
            }
            ToolCall::Playbook { request } => {
                let result = ask_ui(ui, |reply| UiEvent::Playbook { request: request.clone(), reply }).await;
                (result.and_then(|r| r).map_or_else(ToolOutput::Error, ToolOutput::Text), None)
            }
            ToolCall::Schedule { request } => (self.schedule(request), None),
            ToolCall::Settings { request } => (Self::settings(request, ui).await, None),
            ToolCall::UiApps => (blocking(|| a11y::list_apps().map(|apps| apps_text(&apps))).await, None),
            ToolCall::UiElements { app, menu } => {
                let (app, menu) = (app.clone(), menu.clone());
                (blocking(move || a11y::snapshot(app.as_deref(), menu.as_deref()).map(|s| s.describe())).await, None)
            }
            ToolCall::UiAct { id, action, value } => (self.ui_act(*id, action, value.clone()).await, None),
            ToolCall::AppOpen { app, temporary } => (self.app_open(app, *temporary).await, None),
            ToolCall::Invalid { name, error } => {
                (ToolOutput::Error(format!("无法解析工具调用 {name}: {error}")), None)
            }
        }
    }

    /// 编译（并显示）界面；失败时返回给模型看的错误
    async fn render(request: &RenderRequest, op: RenderOp, ui: &impl Fn(UiEvent)) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        ui(UiEvent::Render { request: request.clone(), op, reply: tx });
        rx.await.unwrap_or_else(|_| Err("界面线程没有响应".into()))
    }

    fn render_failed(&mut self, diagnostics: &str) -> ToolOutput {
        self.render_failures += 1;
        if self.render_failures >= MAX_RENDER_RETRIES {
            ToolOutput::Error(format!(
                "Slint 编译仍然失败（已失败 {} 次）。不要再重试，用一句话告诉用户没能画出来。\n{diagnostics}",
                self.render_failures
            ))
        } else {
            ToolOutput::Error(format!("Slint 编译失败，请修正后用同一个 id 重新调用 render_ui：\n{diagnostics}"))
        }
    }

    /// 按编号操作界面元素
    async fn ui_act(&mut self, id: u32, action: &str, value: Option<String>) -> ToolOutput {
        let Some(element) = a11y::element(id) else {
            return ToolOutput::Error(format!("没有编号 {id} 的元素，先用 ui_elements 或带 marks 的截图读取"));
        };
        let act = match action {
            "press" => a11y::Action::Press,
            "focus" => a11y::Action::Focus,
            "show_menu" => a11y::Action::ShowMenu,
            "raise" => a11y::Action::Raise,
            "set_value" => match value {
                Some(v) => a11y::Action::SetValue(v),
                None => return ToolOutput::Error("set_value 需要 value".into()),
            },
            "click" => return self.ui_click(&element).await,
            other => return ToolOutput::Error(format!("不支持的操作 {other}")),
        };
        let output = blocking(move || a11y::perform(id, &act)).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        output
    }

    /// 在元素中心点鼠标。元素所在应用不在前台时，先临时切过去（任务结束后切回）
    async fn ui_click(&mut self, element: &a11y::Element) -> ToolOutput {
        let Some(frame) = element.frame else {
            return ToolOutput::Error(format!("{}「{}」没有位置信息，改用 press", element.kind, element.name));
        };
        let snapshot_app = a11y::last_snapshot().map(|s| s.app).unwrap_or_default();
        let front = blocking(|| Ok(a11y::frontmost_app().unwrap_or_default())).await;
        let is_front = matches!(&front, ToolOutput::Text(f) if *f == snapshot_app);
        if !is_front && element.area != a11y::Area::Dock
            && let Err(e) = self.app_focus(&snapshot_app).await {
                return ToolOutput::Error(format!("{e:#}"));
            }
        let (x, y) = frame.center();
        let mut computer = std::mem::replace(
            &mut self.computer,
            Computer::new(self.cfg.agent.screenshot_max_edge, self.cfg.llm.coord_mode),
        );
        let (computer, result) = tokio::task::spawn_blocking(move || {
            let r = computer.click_screen(x, y);
            (computer, r)
        })
        .await
        .expect("computer 线程崩溃");
        self.computer = computer;
        match result {
            Ok(()) => ToolOutput::Text(format!("已点击{}「{}」", element.kind, element.name)),
            Err(e) => ToolOutput::Error(format!("{e:#}")),
        }
    }

    /// 打开应用或切到前台。temporary 时记住用户原来的前台应用，任务结束后切回
    async fn app_open(&mut self, app: &str, temporary: bool) -> ToolOutput {
        let target = app.to_string();
        let opened = match tokio::task::spawn_blocking(move || a11y::open(&target)).await.expect("线程崩溃") {
            Ok(opened) => opened,
            Err(e) => return ToolOutput::Error(format!("{e:#}")),
        };
        self.remember_app(opened.previous, temporary);
        let mut text = format!("{}「{}」", if opened.launched { "已打开" } else { "已切换到" }, opened.name);
        text += if opened.window { "，窗口在前台" } else { "，但还没看到它的窗口，先读取界面元素或截图看看" };
        if temporary {
            text += "。任务结束后会切回用户原来的应用";
        }
        ToolOutput::Text(text)
    }

    /// 临时把正在运行的应用切到前台，任务结束后切回
    async fn app_focus(&mut self, app: &str) -> Result<()> {
        let target = app.to_string();
        let previous = tokio::task::spawn_blocking(move || a11y::activate(&target)).await.expect("线程崩溃")?;
        tokio::time::sleep(Duration::from_millis(500)).await;
        self.remember_app(previous, true);
        Ok(())
    }

    fn remember_app(&mut self, previous: Option<String>, temporary: bool) {
        if !temporary {
            self.restore_app = None;
        } else if self.restore_app.is_none() {
            // 只记第一次：多次临时切换后，仍然切回任务开始时用户在用的应用
            self.restore_app = self.task_start_app.clone().or(previous);
        }
    }

    /// 弹出确认气泡并等待用户选择（被紧急停止时视为拒绝）
    async fn confirm(message: String, cancel: &CancellationToken, ui: &impl Fn(UiEvent)) -> bool {
        let (tx, rx) = oneshot::channel();
        ui(UiEvent::Confirm { message, reply: tx });
        tokio::select! {
            _ = cancel.cancelled() => false,
            r = rx => r.unwrap_or(false),
        }
    }

    /// 把截图坐标换算成比例，交给界面线程执行
    async fn panel(
        mut req: PanelRequest,
        size: Option<(u32, u32)>,
        mode: CoordMode,
        ui: &impl Fn(UiEvent),
    ) -> Result<Operated, String> {
        for a in &mut req.actions {
            if let (Some(x), Some(y)) = (a.x, a.y) {
                let (w, h) = match (mode, size) {
                    (CoordMode::Norm1000, _) => (1000.0, 1000.0),
                    (CoordMode::Pixel, Some((w, h))) => (f64::from(w), f64::from(h)),
                    (CoordMode::Pixel, None) => {
                        return Err("还没看过这个界面，先用空的 actions 调用一次，拿到画面再按坐标点".into());
                    }
                };
                (a.x, a.y) = (Some((x / w).clamp(0.0, 1.0)), Some((y / h).clamp(0.0, 1.0)));
            }
        }
        ask_ui(ui, |reply| UiEvent::Operate { request: req, reply }).await?
    }

    fn panel_output(&mut self, id: &str, done: Operated) -> ToolOutput {
        let notes = done.notes.join("\n");
        let text = |t: &str| ToolOutput::Text(if t.is_empty() { "已完成".into() } else { t.into() });
        let Some(shot) = done.snapshot.filter(|_| self.cfg.llm.vision) else { return text(&notes) };
        match computer::panel_screenshot(shot.image, &shot.clicks) {
            Ok(mut s) => {
                self.panel_sizes.insert(id.to_string(), (s.width, s.height));
                let caption = format!("界面「{id}」现在的样子，坐标以这张图为准。{notes}");
                s.caption = Some(caption);
                ToolOutput::Image(s)
            }
            Err(e) => text(&format!("{notes}\n（画面读取失败：{e:#}）")),
        }
    }

    /// 工具箱：保存、打开自己画过的界面
    fn toolbox<'a>(
        &self,
        req: &'a ToolboxRequest,
        ui: &'a impl Fn(UiEvent),
    ) -> impl Future<Output = Result<String, String>> + 'a {
        let id = req.id.as_deref().map(str::trim).filter(|i| !i.is_empty()).ok_or("缺少 id");
        // 数据库操作先同步做完，只有打开界面需要等待
        let step: Result<Result<String, SavedTool>, String> = (|| match req.action.as_str() {
            "list" => {
                let list = tool_catalog(&self.store);
                Ok(Ok(list.unwrap_or_else(|| "工具箱还是空的".into())))
            }
            "save" => {
                let id = id?;
                let name = req.name.as_deref().map(str::trim).filter(|n| !n.is_empty()).ok_or("缺少 name")?;
                let mut request = self
                    .store
                    .last_drawn(id)
                    .map_err(|e| format!("{e:#}"))?
                    .ok_or_else(|| format!("没有找到你用 id「{id}」画成功过的界面，先用 render_ui 画出来"))?;
                if request.ask {
                    return Err("让用户选择的界面是一次性的，不能存进工具箱".into());
                }
                request.ask = false;
                let tool = SavedTool {
                    name: name.into(),
                    description: req.description.clone().unwrap_or_default().trim().into(),
                    request,
                };
                self.store.save_tool(&tool).map_err(|e| format!("{e:#}"))?;
                Ok(Ok(format!("已存进工具箱。用户以后说「打开{name}」就会直接出现")))
            }
            "open" => {
                let id = id?;
                let tools = self.store.saved_tools().map_err(|e| format!("{e:#}"))?;
                let tool = tools.into_iter().find(|t| t.request.id == id || t.name == id);
                tool.map(Err).ok_or_else(|| format!("工具箱里没有「{id}」，先用 list 查看"))
            }
            "delete" => match self.store.delete_tool(id?).map_err(|e| format!("{e:#}"))? {
                true => Ok(Ok("已从工具箱删除，里面保存的内容也一并删除了".into())),
                false => Err("工具箱里没有这个 id".into()),
            },
            other => Err(format!("不支持的 action：{other}")),
        })();
        async move {
            match step? {
                Ok(text) => Ok(text),
                Err(tool) => {
                    Self::render(&tool.request, RenderOp::Show, ui).await?;
                    Ok(format!("已打开「{}」，窗口 id：{}", tool.name, tool.request.id))
                }
            }
        }
    }

    /// 找图片、视频并展示
    async fn media(req: &MediaRequest, ui: &impl Fn(UiEvent)) -> Result<String, String> {
        let query = req.query.clone().unwrap_or_default();
        match req.action.as_str() {
            "open" => {
                let source = req.source.as_deref().map(str::trim).filter(|s| !s.is_empty()).ok_or("缺少 source")?;
                let media = media::load(source).await.map_err(|e| format!("{e:#}"))?;
                let name = || source.split(['?', '#']).next().and_then(|s| s.rsplit('/').next()).unwrap_or(source);
                let title = req.title.clone().filter(|t| !t.trim().is_empty()).unwrap_or_else(|| name().to_string());
                let (id, muted) = (req.id.clone(), req.muted);
                ask_ui(ui, |reply| UiEvent::Show { id, title, media, muted, reply }).await?
            }
            "find" => {
                let (kind, folder) = (req.kind.clone().unwrap_or_else(|| "image".into()), req.folder.clone());
                tokio::task::spawn_blocking(move || media::find(&query, &kind, folder.as_deref()))
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| format!("{e:#}"))
            }
            "search_web" => media::search_web(&query).await.map_err(|e| format!("{e:#}")),
            other => Err(format!("不支持的 action：{other}")),
        }
    }

    /// 操作本程序自己的设置。修改只填进设置窗口，由用户看过后自己点「保存」。
    async fn settings(request: &SettingsRequest, ui: &impl Fn(UiEvent)) -> ToolOutput {
        let result = ask_ui(ui, |reply| UiEvent::Settings { request: request.clone(), reply }).await;
        result.and_then(|r| r).map_or_else(ToolOutput::Error, ToolOutput::Text)
    }

    async fn mcp_call(
        &mut self,
        server: &str,
        tool: &str,
        arguments: Value,
        cancel: &CancellationToken,
        ui: &impl Fn(UiEvent),
    ) -> (ToolOutput, Option<bool>) {
        // 设置了「每次调用都确认」的服务由程序强制确认，不依赖模型判断
        let always_confirm = matches!(self.store.get_mcp_server(server), Ok(Some(s)) if s.config.always_confirm);
        let mut confirmed = None;
        if always_confirm {
            let args = mcp::truncate(&arguments.to_string(), 120);
            let approved = Self::confirm(format!("调用 MCP「{server}」的工具 {tool}：{args}"), cancel, ui).await;
            if !approved {
                return (ToolOutput::Text("用户拒绝了这次调用，请停止该操作并告知用户".into()), Some(false));
            }
            confirmed = Some(true);
        }
        let stored = match mcp::load(&self.store, server) {
            Ok(s) => s,
            Err(e) => return (ToolOutput::Error(format!("{e:#}")), confirmed),
        };
        let result = tokio::select! {
            _ = cancel.cancelled() => return (ToolOutput::Error("用户中断了任务".into()), confirmed),
            r = self.mcp.call(&stored, tool, arguments) => r,
        };
        let output = match result {
            Ok(out) => {
                if let Some(tools) = out.fetched_tools
                    && let Err(e) = self.store.save_mcp_tools(server, &tools)
                {
                    tracing::warn!("缓存 MCP 工具列表失败: {e:#}");
                }
                let text = mcp::truncate(&out.text, mcp::MAX_RESULT_CHARS);
                if out.is_error { ToolOutput::Error(text) } else { ToolOutput::Text(text) }
            }
            Err(e) => ToolOutput::Error(format!("{e:#}")),
        };
        (output, confirmed)
    }

    async fn mcp_manage(
        &mut self,
        req: &McpManageRequest,
        cancel: &CancellationToken,
        ui: &impl Fn(UiEvent),
    ) -> (ToolOutput, Option<bool>) {
        let result: Result<(String, Option<bool>), String> = async {
            let name = || req.name.clone().filter(|n| !n.is_empty()).ok_or_else(|| "缺少 name".to_string());
            match req.action.as_str() {
                "list" => Ok((self.mcp_status_text(), None)),
                "add" | "update" => {
                    let name = name()?;
                    let existing = self.store.get_mcp_server(&name).map_err(|e| e.to_string())?;
                    let config = match (req.action.as_str(), existing) {
                        ("add", Some(_)) => return Err(format!("已经有名为 {name} 的服务，修改请用 update")),
                        ("update", None) => return Err(format!("没有名为 {name} 的服务")),
                        (_, existing) => merge_mcp_config(&name, existing.map(|s| s.config), req)?,
                    };
                    config.validate()?;
                    let verb = if req.action == "add" { "新增" } else { "修改" };
                    let message = format!("{verb} MCP 服务「{name}」：{}", config.describe_for_confirm());
                    if !Self::confirm(message, cancel, ui).await {
                        return Ok(("用户没有同意，配置未保存".to_string(), Some(false)));
                    }
                    self.store.upsert_mcp_server(&config).map_err(|e| e.to_string())?;
                    self.mcp.disconnect(&name).await;
                    Ok((
                        format!("已{verb}服务 {name}。用到时会自动连接；可以先用 mcp_list_tools 查看它有哪些工具。"),
                        Some(true),
                    ))
                }
                "remove" => {
                    let name = name()?;
                    self.mcp.disconnect(&name).await;
                    match self.store.delete_mcp_server(&name).map_err(|e| e.to_string())? {
                        true => Ok((format!("已删除服务 {name}"), None)),
                        false => Err(format!("没有名为 {name} 的服务")),
                    }
                }
                "enable" | "disable" => {
                    let name = name()?;
                    let mut server = self
                        .store
                        .get_mcp_server(&name)
                        .map_err(|e| e.to_string())?
                        .ok_or_else(|| format!("没有名为 {name} 的服务"))?;
                    server.config.enabled = req.action == "enable";
                    self.store.upsert_mcp_server(&server.config).map_err(|e| e.to_string())?;
                    self.mcp.disconnect(&name).await;
                    Ok((format!("已{}服务 {name}", if server.config.enabled { "启用" } else { "停用" }), None))
                }
                other => Err(format!("不支持的 action：{other}")),
            }
        }
        .await;
        match result {
            Ok((text, confirmed)) => (ToolOutput::Text(text), confirmed),
            Err(e) => (ToolOutput::Error(e), None),
        }
    }

    /// 全部 MCP 服务及状态（给 mcp_manage list 用）
    fn mcp_status_text(&self) -> String {
        let servers = match self.store.list_mcp_servers() {
            Ok(s) if s.is_empty() => return "还没有配置任何 MCP 服务".into(),
            Ok(s) => s,
            Err(e) => return format!("读取失败：{e}"),
        };
        servers
            .iter()
            .map(|s| {
                let c = &s.config;
                let state = match (c.enabled, self.mcp.is_connected(&c.name)) {
                    (false, _) => "已停用",
                    (true, true) => "已连接",
                    (true, false) => "未连接（用到时自动连接）",
                };
                let tools = match &s.tools {
                    Some(t) => format!("{} 个工具", t.len()),
                    None => "尚未获取工具列表".into(),
                };
                format!(
                    "- {}：{}｜{}｜{}｜{}｜闲置 {} 分钟断开{}",
                    c.name,
                    if c.description.is_empty() { "（无说明）" } else { &c.description },
                    state,
                    c.describe_for_confirm(),
                    tools,
                    c.idle_minutes,
                    if c.always_confirm { "｜每次调用都确认" } else { "" }
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// 最早一个 MCP 连接闲置到期的时刻
    pub fn mcp_next_expiry(&self) -> Option<Instant> {
        self.mcp.next_expiry()
    }

    /// 到期时调用：断开闲置超时的 MCP 连接
    pub async fn mcp_tick(&mut self) {
        self.mcp.reap_idle(Instant::now()).await;
    }

    /// 设置窗口修改了某个 MCP 服务：断开旧连接，并刷新系统提示里的服务清单
    pub async fn mcp_changed(&mut self, name: &str) {
        self.mcp.disconnect(name).await;
        self.rebuild_system_prompt();
    }

    pub async fn shutdown(&mut self) {
        self.mcp.disconnect_all().await;
    }

    fn rebuild_system_prompt(&mut self) {
        self.system_prompt = prompt::build_system_prompt(
            playbook::load(&self.playbook_file).as_deref(),
            mcp_catalog(&self.store).as_deref(),
            tool_catalog(&self.store).as_deref(),
        );
    }

    /// 用户消息 = （新一轮对话开头的记忆摘要）+ 时间 + 指令
    fn compose_user_text(&self, instruction: &str, stage: &str) -> String {
        let now = chrono::Local::now().format("%Y-%m-%d %H:%M %A");
        let mut text = String::new();
        if self.history.is_empty()
            && let Some(summary) = &self.summary {
                text.push_str(&format!("【记忆摘要】\n{summary}\n\n"));
            }
        text.push_str(&format!("[{now}]\n"));
        if !stage.is_empty() {
            text.push_str(&format!("[屏幕上正在展示：\n{stage}]\n"));
        }
        text.push_str(instruction);
        text
    }

    fn append(&mut self, task_id: Option<i64>, message: Value) -> Result<()> {
        self.store.append_message(task_id, &self.provider_id, &message)?;
        self.history.push(message);
        Ok(())
    }

    /// 上下文快用完时才压缩（需求 §6.3）：当前历史 + 一个任务的余量超过阈值。
    async fn maybe_compact(&mut self) -> Result<()> {
        if self.history.is_empty() {
            return Ok(());
        }
        let current = self.last_context_tokens.unwrap_or_else(|| estimate_tokens(&self.history));
        let threshold = (self.cfg.llm.context_window as f64 * self.cfg.agent.compact_ratio) as u64;
        if current + self.cfg.agent.task_reserve_tokens <= threshold {
            return Ok(());
        }
        tracing::info!("上下文约 {current} token，超过阈值 {threshold}，开始压缩");
        self.compact().await
    }

    /// 把当前全部历史总结为记忆摘要，之后的对话从摘要开始（需求 §7.3）
    async fn compact(&mut self) -> Result<()> {
        let summary = self.provider.summarize(&self.system_prompt, prompt::COMPACT_PROMPT, &self.history).await?;
        self.store.record_compaction(&self.provider_id, &summary)?;
        self.history.clear();
        self.summary = Some(summary);
        self.last_context_tokens = None;
        // 反正缓存已经失效，顺便把工具箱、MCP 清单更新到最新
        self.rebuild_system_prompt();
        Ok(())
    }

    /// `/compact` 命令：作为任务记录，但不进入对话历史。
    async fn run_compact(&mut self, instruction: &str, input_kind: &str, cancel: &CancellationToken, ui: &impl Fn(UiEvent)) {
        let task_id = self.store.create_task(instruction, input_kind).ok();
        let (status, text, ok) = self.compact_with_report(cancel).await;
        if let Some(id) = task_id {
            let _ = self.store.finish_task(id, status, &text, 0, &Usage::default());
        }
        ui(UiEvent::Finished { text, ok });
    }

    /// 立即压缩全部历史，返回给用户看的结果
    async fn compact_with_report(&mut self, cancel: &CancellationToken) -> (TaskStatus, String, bool) {
        if self.history.is_empty() {
            return (TaskStatus::Done, "目前没有需要压缩的对话".to_string(), true);
        }
        let count = self.history.len();
        let tokens = self.last_context_tokens.unwrap_or_else(|| estimate_tokens(&self.history));
        tracing::info!("手动压缩：{count} 条消息，约 {tokens} token");
        tokio::select! {
            _ = cancel.cancelled() => (TaskStatus::Cancelled, "已停止，没有压缩".to_string(), false),
            r = self.compact() => match r {
                Ok(()) => (
                    TaskStatus::Done,
                    format!("已压缩：{count} 条消息（约 {} 千 token）总结成了记忆摘要", tokens.div_ceil(1000)),
                    true,
                ),
                Err(e) => (TaskStatus::Failed, format!("压缩失败：{e:#}"), false),
            },
        }
    }
}

/// 在阻塞线程里执行（AX 调用是跨进程通信，可能耗时），结果转为工具输出
async fn blocking(f: impl FnOnce() -> Result<String> + Send + 'static) -> ToolOutput {
    match tokio::task::spawn_blocking(f).await {
        Ok(Ok(text)) => ToolOutput::Text(text),
        Ok(Err(e)) => ToolOutput::Error(format!("{e:#}")),
        Err(e) => ToolOutput::Error(format!("内部错误：{e}")),
    }
}

fn apps_text(apps: &[a11y::AppInfo]) -> String {
    apps.iter()
        .map(|a| {
            let windows = if a.windows.is_empty() { "无窗口".to_string() } else { a.windows.join("、") };
            format!("- {}{}：{windows}", a.name, if a.frontmost { "（前台）" } else { "" })
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 系统提示里的 MCP 服务清单（只列启用的服务；每个服务一行，不含参数细节）
/// 工具箱里有什么，附在系统提示里
fn tool_catalog(store: &Store) -> Option<String> {
    let tools = store.saved_tools().inspect_err(|e| tracing::warn!("读取工具箱失败: {e:#}")).ok()?;
    (!tools.is_empty()).then(|| tools.iter().map(SavedTool::describe).collect::<Vec<_>>().join("\n"))
}

fn mcp_catalog(store: &Store) -> Option<String> {
    let servers = store.list_mcp_servers().ok()?;
    let lines: Vec<String> = servers
        .iter()
        .filter(|s| s.config.enabled)
        .map(|s| {
            let tools = match &s.tools {
                Some(t) if !t.is_empty() => {
                    let names: Vec<&str> = t.iter().take(12).map(|t| t.name.as_str()).collect();
                    let more = if t.len() > names.len() { format!(" 等 {} 个", t.len()) } else { String::new() };
                    format!("工具：{}{more}", names.join("、"))
                }
                Some(_) => "没有工具".into(),
                None => "工具列表尚未获取，用 mcp_list_tools 查看".into(),
            };
            let desc = if s.config.description.is_empty() { "（无说明）" } else { &s.config.description };
            format!("- {}：{desc}（{tools}）", s.config.name)
        })
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// 把 mcp_manage 的参数合并进已有配置（新增时 existing 为 None）
fn merge_mcp_config(
    name: &str,
    existing: Option<mcp::ServerConfig>,
    req: &McpManageRequest,
) -> Result<mcp::ServerConfig, String> {
    use mcp::Transport;
    let transport = match (&existing, &req.url, &req.command) {
        (_, Some(url), _) => Transport::Http {
            url: url.clone(),
            headers: req.headers.clone().unwrap_or_else(|| match &existing {
                Some(mcp::ServerConfig { transport: Transport::Http { headers, .. }, .. }) => headers.clone(),
                _ => Default::default(),
            }),
        },
        (_, None, Some(command)) => Transport::Stdio {
            command: command.clone(),
            args: req.args.clone().unwrap_or_default(),
            env: req.env.clone().unwrap_or_default(),
        },
        (Some(old), None, None) => match old.transport.clone() {
            Transport::Stdio { command, args, env } => Transport::Stdio {
                command,
                args: req.args.clone().unwrap_or(args),
                env: req.env.clone().unwrap_or(env),
            },
            Transport::Http { url, headers } => Transport::Http { url, headers: req.headers.clone().unwrap_or(headers) },
        },
        (None, None, None) => return Err("新增服务需要 command（本地命令）或 url（远程服务）".into()),
    };
    let base = existing.unwrap_or(mcp::ServerConfig {
        name: name.to_string(),
        description: String::new(),
        transport: transport.clone(),
        enabled: true,
        idle_minutes: mcp::DEFAULT_IDLE_MINUTES,
        always_confirm: false,
    });
    Ok(mcp::ServerConfig {
        name: name.to_string(),
        description: req.description.clone().unwrap_or(base.description),
        transport,
        enabled: base.enabled,
        idle_minutes: req.idle_minutes.unwrap_or(base.idle_minutes).clamp(1, 24 * 60),
        always_confirm: req.always_confirm.unwrap_or(base.always_confirm),
    })
}

/// mcp_list_tools 的结果：每个工具的名称、说明和参数格式
fn mcp_tools_text(server: &str, tools: &[mcp::ToolInfo]) -> String {
    if tools.is_empty() {
        return format!("服务 {server} 没有提供工具");
    }
    let body = tools
        .iter()
        .map(|t| format!("## {}\n{}\n参数：{}", t.name, t.description, t.input_schema))
        .collect::<Vec<_>>()
        .join("\n\n");
    mcp::truncate(&format!("服务 {server} 的工具（调用时用 mcp_call）：\n\n{body}"), mcp::MAX_RESULT_CHARS)
}

/// 是否是 `/compact` 命令（在本地直接处理，不交给模型）。
///
/// 只认这一种明确的写法。自然语言（「压缩一下上下文」）交给模型判断是要求还是讨论，
/// 关键字匹配分不清「压缩上下文」和「压缩上下文是什么意思」。
fn is_compact_command(instruction: &str) -> bool {
    instruction.trim().eq_ignore_ascii_case("/compact")
}

/// 粗略估算 token：截图按 1600 计，其余文字按 3 字节 1 token。
fn estimate_tokens(history: &[Value]) -> u64 {
    fn walk(v: &Value, total: &mut u64) {
        match v {
            Value::String(s) if s.len() > 1024 && s.contains("/9j/") => *total += 1600,
            Value::String(s) => *total += s.len() as u64 / 3 + 1,
            Value::Array(a) => a.iter().for_each(|x| walk(x, total)),
            Value::Object(m) => m.values().for_each(|x| walk(x, total)),
            _ => *total += 1,
        }
    }
    let mut total = 0;
    history.iter().for_each(|m| walk(m, &mut total));
    total
}

/// 向界面线程发一个请求并等待回复
async fn ask_ui<T>(ui: &impl Fn(UiEvent), event: impl FnOnce(oneshot::Sender<T>) -> UiEvent) -> Result<T, String> {
    let (tx, rx) = oneshot::channel();
    ui(event(tx));
    rx.await.map_err(|_| "界面线程没有响应".into())
}

/// 用户的选择 → 给模型看的结果
fn answer_text(answer: Option<Answer>) -> String {
    match answer {
        Some(Answer::Chosen(v)) if v.trim().is_empty() => "用户做出了选择，但界面没有传回内容。检查 Host.answer 的参数".into(),
        Some(Answer::Chosen(v)) => format!("用户选择了：{v}"),
        Some(Answer::Said(t)) => format!("用户没有点界面里的选项，而是直接说：{t}"),
        Some(Answer::TimedOut) => "用户一直没有选择，界面已关闭。用一句话说明情况后结束，不要再问一遍".into(),
        None => "用户关掉了界面，没有选择，表示不想继续。用一句话说明情况后结束，不要再问一遍".into(),
    }
}

/// 等到指定时刻（None 不等），用户取消时提前返回
async fn wait_until(at: Option<Instant>, cancel: &CancellationToken) {
    if let Some(t) = at {
        tokio::select! {
            () = cancel.cancelled() => {}
            () = tokio::time::sleep_until(t.into()) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::json;

    use super::*;

    #[test]
    fn compact_command_detection() {
        assert!(is_compact_command("/compact"));
        assert!(is_compact_command("  /COMPACT "));
        // 自然语言一律交给模型判断，包括「压缩上下文」本身
        for no in ["压缩上下文", "压缩上下文是什么意思", "我们讨论一下压缩上下文", "/compact 一下", "帮我把文件夹压缩成zip"] {
            assert!(!is_compact_command(no), "不应在本地直接执行：{no}");
        }
    }

    /// 用模拟模型和临时数据库跑一遍：产生历史 → 询问（不压缩）→ 要求压缩 → /compact → 新任务带上摘要
    #[tokio::test]
    async fn manual_compaction_end_to_end() {
        let dir = std::env::temp_dir().join(format!("desk-agent-test-{}", std::process::id()));
        let shots = dir.join("screenshots");
        std::fs::create_dir_all(&shots).unwrap();
        let store = Store::open(&dir.join("test.sqlite3"), &shots).unwrap();
        let mut agent = Agent::new(Config::mock(), store, dir.join("playbook.md")).unwrap();

        let results: Arc<Mutex<Vec<(String, bool)>>> = Arc::default();
        let ui = {
            let results = results.clone();
            move |ev: UiEvent| match ev {
                UiEvent::Render { reply, .. } => {
                    let _ = reply.send(Ok(()));
                }
                UiEvent::Confirm { reply, .. } => {
                    let _ = reply.send(true);
                }
                UiEvent::Settings { reply, .. } => {
                    let _ = reply.send(Err("测试里没有设置窗口".into()));
                }
                UiEvent::Operate { .. } | UiEvent::Playbook { .. } | UiEvent::Unheard { .. } | UiEvent::Due { .. } | UiEvent::Show { .. } | UiEvent::Window { .. } | UiEvent::Stage { .. } => {}
                UiEvent::Finished { text, ok } => results.lock().unwrap().push((text, ok)),
            }
        };
        let last = |r: &Arc<Mutex<Vec<(String, bool)>>>| r.lock().unwrap().last().cloned().unwrap();

        agent.run("放个烟花", "text", CancellationToken::new(), Talk::none(), &ui).await;
        assert!(last(&results).1, "{:?}", last(&results));
        assert!(agent.history.len() >= 4);

        // 询问压缩是什么：模型不调用工具，不压缩
        agent.run("压缩上下文是什么意思", "text", CancellationToken::new(), Talk::none(), &ui).await;
        assert!(!agent.history.is_empty());
        assert!(agent.summary.is_none());
        let before = agent.history.len();

        // 明确要求：模型调用 compact_context，任务结束后压缩（本次任务的 4 条消息也一并压缩）
        agent.run("压缩上下文", "text", CancellationToken::new(), Talk::none(), &ui).await;
        let (text, ok) = last(&results);
        assert!(ok && text.starts_with(&format!("已压缩：{} 条消息", before + 4)), "{text}");
        assert!(agent.history.is_empty());
        assert!(agent.summary.is_some());

        agent.run("/compact", "text", CancellationToken::new(), Talk::none(), &ui).await;
        assert_eq!(last(&results).0, "目前没有需要压缩的对话");

        agent.run("放个烟花", "text", CancellationToken::new(), Talk::none(), &ui).await;
        let first = agent.history[0]["content"].as_str().unwrap_or_default();
        assert!(first.contains("【记忆摘要】"), "{first}");

        // 重启后应恢复为「摘要 + 压缩后的新消息」
        let store = Store::open(&dir.join("test.sqlite3"), &shots).unwrap();
        let reopened = Agent::new(Config::mock(), store, dir.join("playbook.md")).unwrap();
        assert_eq!(reopened.history.len(), agent.history.len());
        assert!(reopened.summary.is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// render_ui 的 ask：点选、打字回答、关掉界面、中断任务，都要让模型得到明确结果
    #[tokio::test]
    async fn ask_returns_the_choice() {
        let dir = std::env::temp_dir().join(format!("desk-agent-ask-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("shots")).unwrap();
        let store = Store::open(&dir.join("t.sqlite3"), &dir.join("shots")).unwrap();
        let mut agent = Agent::new(Config::mock(), store, dir.join("playbook.md")).unwrap();
        let call = ToolCall::RenderUi(RenderRequest {
            id: "dinner".into(),
            mode: crate::llm::UiMode::Overlay,
            code: String::new(),
            script: None,
            duration: None,
            title: None,
            ask: true,
        });
        for (answer, expected) in [
            (Some(Answer::Chosen("火锅".into())), "用户选择了：火锅"),
            (Some(Answer::Said("都不要，喝粥".into())), "直接说：都不要，喝粥"),
            (Some(Answer::TimedOut), "一直没有选择"),
            (None, "关掉了界面"),
        ] {
            let ui = |ev: UiEvent| {
                if let UiEvent::Render { op: RenderOp::Ask(tx), reply, .. } = ev {
                    let _ = reply.send(Ok(()));
                    if let Some(a) = answer.clone() {
                        let _ = tx.send(a);
                    }
                }
            };
            let (output, _) = agent.execute(&call, &CancellationToken::new(), &ui).await;
            assert!(matches!(&output, ToolOutput::Text(t) if t.contains(expected)), "{output:?}");
        }
        // 用户一直没选时按紧急停止：立即结束等待
        let cancel = CancellationToken::new();
        let held = Mutex::new(None);
        let ui = |ev: UiEvent| {
            if let UiEvent::Render { op: RenderOp::Ask(tx), reply, .. } = ev {
                let _ = reply.send(Ok(()));
                *held.lock().unwrap() = Some(tx);
                cancel.cancel();
            }
        };
        let (output, _) = agent.execute(&call, &cancel, &ui).await;
        assert!(matches!(output, ToolOutput::Error(_)));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 工具箱：画过才能存；重新打开用的是同一份代码；清单进系统提示
    #[tokio::test]
    async fn toolbox_keeps_drawn_tools() {
        let dir = std::env::temp_dir().join(format!("desk-agent-toolbox-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("shots")).unwrap();
        let store = Store::open(&dir.join("t.sqlite3"), &dir.join("shots")).unwrap();
        let mut agent = Agent::new(Config::mock(), store, dir.join("playbook.md")).unwrap();
        let shown = Mutex::new(Vec::<String>::new());
        let ui = |ev: UiEvent| {
            if let UiEvent::Render { request, reply, .. } = ev {
                shown.lock().unwrap().push(request.code);
                let _ = reply.send(Ok(()));
            }
        };
        let call = |action: &str, id: &str| ToolCall::Toolbox {
            request: ToolboxRequest {
                action: action.into(),
                id: Some(id.into()),
                name: Some("天气卡片".into()),
                description: Some("看天气".into()),
            },
        };
        let cancel = CancellationToken::new();
        assert!(matches!(agent.execute(&call("save", "weather"), &cancel, &ui).await.0, ToolOutput::Error(_)));
        agent.run("看看天气", "text", CancellationToken::new(), Talk::none(), &ui).await;
        assert!(matches!(agent.execute(&call("save", "weather"), &cancel, &ui).await.0, ToolOutput::Text(_)));
        assert!(matches!(agent.execute(&call("open", "weather"), &cancel, &ui).await.0, ToolOutput::Text(_)));
        {
            let shown = shown.lock().unwrap();
            assert_eq!((shown.len(), &shown[0]), (2, &shown[1]));
        }
        assert!(!agent.system_prompt.contains("天气卡片（id"));
        agent.rebuild_system_prompt();
        assert!(agent.system_prompt.contains("- 天气卡片（id：weather）：看天气"));
        assert!(matches!(agent.execute(&call("delete", "weather"), &cancel, &ui).await.0, ToolOutput::Text(_)));
        assert!(matches!(agent.execute(&call("open", "weather"), &cancel, &ui).await.0, ToolOutput::Error(_)));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 插话：思考中插话立即改方向；正在输入时停手；收尾时说的话也不会丢
    #[tokio::test]
    async fn interjections_steer_the_task() {
        let dir = std::env::temp_dir().join(format!("desk-agent-talk-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("shots")).unwrap();
        let store = Store::open(&dir.join("t.sqlite3"), &dir.join("shots")).unwrap();
        let mut agent = Agent::new(Config::mock(), store, dir.join("playbook.md")).unwrap();
        let log = Mutex::new(Vec::<(String, Instant)>::new());
        let ui = |ev: UiEvent| {
            let text = match ev {
                UiEvent::Render { reply, request, .. } => {
                    let _ = reply.send(Ok(()));
                    request.id
                }
                UiEvent::Finished { text, .. } => text,
                UiEvent::Unheard { text } => format!("没听到 {text}"),
                _ => return,
            };
            log.lock().unwrap().push((text, Instant::now()));
        };
        let (typing_tx, typing) = tokio::sync::watch::channel(false);
        let talk = || {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            (tx, Talk::new(rx, typing.clone()))
        };

        // 模型思考需要 400ms，100ms 时插话：不等它想完，直接按新的话做
        let (tx, t) = talk();
        let say = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            tx.send("改成放烟花".into()).unwrap();
        };
        tokio::join!(agent.run("看看天气", "text", CancellationToken::new(), t, &ui), say);
        let ids: Vec<String> = log.lock().unwrap().drain(..).map(|l| l.0).collect();
        assert_eq!(ids[0], "fireworks", "{ids:?}");
        assert_eq!(ids.len(), 2, "原来的天气界面不应再画: {ids:?}");

        // 用户在输入：动作要等他说完；说完的话优先，原来的动作不做
        let (tx, t) = talk();
        typing_tx.send_replace(true);
        let started = Instant::now();
        let say = async {
            tokio::time::sleep(Duration::from_millis(900)).await;
            tx.send("还是放烟花".into()).unwrap();
            typing_tx.send_replace(false);
        };
        tokio::join!(agent.run("看看天气", "text", CancellationToken::new(), t, &ui), say);
        let entries: Vec<_> = log.lock().unwrap().drain(..).collect();
        assert_eq!(entries[0].0, "fireworks", "{entries:?}");
        assert!(entries[0].1 - started > Duration::from_millis(900), "输入期间不应动手");

        // 历史保持合法：每个工具调用都有结果，最后一条是 assistant
        let pending: Vec<String> = agent.history.iter().flat_map(|m| agent.provider.pending_calls(m)).collect();
        let answered = agent.history.iter().filter(|m| m["role"] == "tool").count();
        assert_eq!(pending.len(), answered);
        assert_eq!(agent.history.last().unwrap()["role"], "assistant");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 定时：设定 → 到点取出（只取一次）→ 提前构思但准点才画 → 完成；模型不可用时退回文字提醒
    #[tokio::test]
    async fn schedule_wakes_on_time() {
        let dir = std::env::temp_dir().join(format!("desk-agent-schedule-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("shots")).unwrap();
        let store = Store::open(&dir.join("t.sqlite3"), &dir.join("shots")).unwrap();
        let mut agent = Agent::new(Config::mock(), store, dir.join("playbook.md")).unwrap();
        let log = Mutex::new(Vec::<(String, chrono::DateTime<Local>)>::new());
        let ui = |ev: UiEvent| {
            let text = match ev {
                UiEvent::Render { reply, request, op } => {
                    let _ = reply.send(Ok(()));
                    if matches!(op, RenderOp::Check) {
                        return;
                    }
                    request.id
                }
                UiEvent::Due { title } => format!("到点 {title}"),
                UiEvent::Finished { text, ok } => format!("{ok} {text}"),
                _ => return,
            };
            log.lock().unwrap().push((text, Local::now()));
        };
        let create = |secs: i64, note: &str| ScheduleRequest {
            action: "create".into(),
            after_seconds: Some(secs),
            title: Some(note.into()),
            note: Some(note.into()),
            ..Default::default()
        };

        assert!(agent.next_wake().is_none());
        agent.instruction = "三秒后放烟花".into();
        assert!(matches!(agent.schedule(&create(3, "放个烟花庆祝")), ToolOutput::Text(_)));
        let wait = agent.next_wake().unwrap();
        assert!(wait <= Duration::from_secs(2), "应提前叫醒: {wait:?}");
        assert!(agent.take_due().is_empty());
        tokio::time::sleep(wait + Duration::from_millis(20)).await;
        let due = agent.take_due();
        assert_eq!((due.len(), due[0].origin.as_str()), (1, "三秒后放烟花"));
        assert!(agent.take_due().is_empty() && agent.next_wake().is_none(), "同一个定时不能取两次");

        agent.run_scheduled(&due[0], CancellationToken::new(), Talk::none(), ui).await;
        {
            let log = log.lock().unwrap();
            assert_eq!(log[0].0, "fireworks");
            let late = (log[0].1 - due[0].due).num_milliseconds();
            assert!((0..1000).contains(&late), "应准点绘制，偏差 {late}ms");
            assert!(log[1].0.starts_with("true"), "{log:?}");
        }
        assert!(agent.store.pending_schedules().unwrap().is_empty());

        // 到点时还没画好：先准时显示文字，画面随后补上
        agent.schedule(&create(1, "再放个烟花"));
        tokio::time::sleep(Duration::from_millis(1050)).await;
        let due = agent.take_due();
        log.lock().unwrap().clear();
        agent.run_scheduled(&due[0], CancellationToken::new(), Talk::none(), ui).await;
        let order: Vec<String> = log.lock().unwrap().iter().map(|l| l.0.clone()).collect();
        assert_eq!(order[..2], ["到点 再放个烟花", "fireworks"]);

        // 模型不可用：到点仍有文字提醒
        agent.config_error = Some("没有配置".into());
        agent.schedule(&create(1, "关火"));
        tokio::time::sleep(Duration::from_millis(1100)).await;
        let due = agent.take_due();
        agent.run_scheduled(&due[0], CancellationToken::new(), Talk::none(), ui).await;
        assert_eq!(log.lock().unwrap().last().unwrap().0, "true 关火");

        // 取消后不再触发
        agent.schedule(&create(600, "取消我"));
        let id = agent.store.pending_schedules().unwrap()[0].id;
        let cancel = ScheduleRequest { action: "cancel".into(), id: Some(id), ..Default::default() };
        assert!(matches!(agent.schedule(&cancel), ToolOutput::Text(_)));
        assert!(agent.next_wake().is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 不经过模型，直接执行 MCP 工具调用：新增（需确认）→ 列表 → 查看工具 → 调用 → 强制确认 → 系统提示清单
    #[tokio::test]
    async fn mcp_tools_through_agent() {
        let dir = std::env::temp_dir().join(format!("desk-agent-mcp-agent-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("shots")).unwrap();
        let store = Store::open(&dir.join("t.sqlite3"), &dir.join("shots")).unwrap();
        let mut agent = Agent::new(Config::mock(), store, dir.join("playbook.md")).unwrap();
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/mcp_echo_server.py");

        let answer = Arc::new(Mutex::new(true));
        let asked: Arc<Mutex<Vec<String>>> = Arc::default();
        let ui = {
            let (answer, asked) = (answer.clone(), asked.clone());
            move |ev: UiEvent| {
                if let UiEvent::Confirm { message, reply } = ev {
                    asked.lock().unwrap().push(message);
                    let _ = reply.send(*answer.lock().unwrap());
                }
            }
        };
        let cancel = CancellationToken::new();
        let text = |o: &ToolOutput| match o {
            ToolOutput::Text(t) => t.clone(),
            ToolOutput::Error(e) => format!("ERR {e}"),
            ToolOutput::Image(_) => "IMAGE".into(),
        };

        // 新增：用户拒绝 → 不保存
        *answer.lock().unwrap() = false;
        let add = ToolCall::McpManage(McpManageRequest {
            action: "add".into(),
            name: Some("echo-test".into()),
            description: Some("回声测试".into()),
            command: Some(crate::mcp::TEST_PYTHON.into()),
            args: Some(vec![script.into()]),
            ..Default::default()
        });
        let (out, confirmed) = agent.execute(&add, &cancel, &ui).await;
        assert_eq!(confirmed, Some(false), "{}", text(&out));
        assert!(agent.store.get_mcp_server("echo-test").unwrap().is_none());
        assert!(asked.lock().unwrap()[0].contains(&format!("{} {script}", crate::mcp::TEST_PYTHON)), "确认里要有完整命令");

        // 新增：用户同意 → 保存但不连接
        *answer.lock().unwrap() = true;
        let (out, confirmed) = agent.execute(&add, &cancel, &ui).await;
        assert_eq!(confirmed, Some(true), "{}", text(&out));
        assert!(!agent.mcp.is_connected("echo-test"));

        let list = ToolCall::McpManage(McpManageRequest { action: "list".into(), ..Default::default() });
        let (out, _) = agent.execute(&list, &cancel, &ui).await;
        assert!(text(&out).contains("echo-test：回声测试｜未连接"), "{}", text(&out));

        // 查看工具：没有缓存时连接并缓存
        let ls = ToolCall::McpListTools { server: "echo-test".into(), refresh: false };
        let (out, _) = agent.execute(&ls, &cancel, &ui).await;
        assert!(text(&out).contains("## add"), "{}", text(&out));
        assert!(agent.store.get_mcp_server("echo-test").unwrap().unwrap().tools.is_some());

        let call = ToolCall::McpCall { server: "echo-test".into(), tool_name: "add".into(), arguments: json!({"a": 12, "b": 30}) };
        let (out, _) = agent.execute(&call, &cancel, &ui).await;
        assert_eq!(text(&out), "42");

        // 每次调用都确认：拒绝时不调用
        let update = ToolCall::McpManage(McpManageRequest {
            action: "update".into(),
            name: Some("echo-test".into()),
            always_confirm: Some(true),
            ..Default::default()
        });
        agent.execute(&update, &cancel, &ui).await;
        *answer.lock().unwrap() = false;
        let (out, confirmed) = agent.execute(&call, &cancel, &ui).await;
        assert_eq!(confirmed, Some(false));
        assert!(text(&out).contains("拒绝"), "{}", text(&out));
        assert!(asked.lock().unwrap().last().unwrap().contains("调用 MCP「echo-test」的工具 add"));

        // 系统提示里出现服务清单
        agent.mcp_changed("echo-test").await;
        assert!(agent.system_prompt.contains("- echo-test：回声测试（工具：echo、add、pid）"), "{}", agent.system_prompt);

        // 停用后清单里不再出现
        let disable = ToolCall::McpManage(McpManageRequest { action: "disable".into(), name: Some("echo-test".into()), ..Default::default() });
        agent.execute(&disable, &cancel, &ui).await;
        agent.mcp_changed("echo-test").await;
        assert!(!agent.system_prompt.contains("echo-test"));

        agent.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
