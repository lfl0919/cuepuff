//! 宿主接口 `Host`：Agent 画出来的界面和外界之间唯一的通道（需求 §4.3）。
//! 联网、保存内容、JavaScript、用户选的文件、提醒都从这里走，没开放的就做不到。
//!
//! 请求在 tokio 上异步执行，结果按请求 id 缓存；到达后把 `Host.revision` 加一，
//! 引用了它的绑定会重新求值，从而读取到 `Host.json(...)` 等新结果。

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use anyhow::Result;

use super::Gesture;
use super::files::{self, Picked};
use super::script::{Data, Script};
use crate::llm::RenderRequest;
use crate::store::Store;
use crate::toolbox::{MAX_KEYS, MAX_LIST_ITEMS, MAX_VALUE_CHARS};
use slint::{Model, VecModel};
use slint_interpreter::{ComponentHandle, ComponentInstance, SharedString, Value};

#[derive(Default)]
struct Response {
    status: u16,
    body: String,
    json: Option<serde_json::Value>,
    /// 用户选的文件
    path: Option<PathBuf>,
}

impl Response {
    fn new(status: u16, body: String) -> Self {
        let json = serde_json::from_str(&body).ok();
        Self { status, body, json, path: None }
    }
}

type Responses = Arc<Mutex<HashMap<String, Response>>>;

#[derive(Clone)]
pub struct HostContext {
    store: Rc<Store>,
    runtime: tokio::runtime::Handle,
    http: reqwest::Client,
}

impl HostContext {
    pub fn new(runtime: tokio::runtime::Handle, store: Rc<Store>) -> Self {
        Self { store, runtime, http: reqwest::Client::new() }
    }

    /// 这个界面以前保存的内容
    pub fn saved(&self, ui_id: &str) -> Vec<(String, String)> {
        self.store.tool_data(ui_id).inspect_err(|e| tracing::warn!("读取界面 {ui_id} 的内容失败: {e:#}")).unwrap_or_default()
    }

    /// 异步发出一个请求，结果写入缓存后把 `Host.revision` 加一
    #[allow(clippy::too_many_arguments)]
    fn dispatch(
        &self,
        ui_id: &str,
        cache: &Responses,
        weak: &slint::Weak<ComponentInstance>,
        id: String,
        method: String,
        url: String,
        headers: String,
        body: String,
    ) {
        if self.has_read_files(ui_id) {
            tracing::warn!("界面 {ui_id} 读过用户的文件，不允许联网: {method} {url}");
            cache.lock().unwrap().insert(id, Response::new(403, NO_NETWORK.into()));
            let _ = weak.upgrade_in_event_loop(|inst| bump(&inst, "revision"));
            return;
        }
        tracing::info!("界面 {ui_id} 请求 {method} {url}");
        let (http, cache, weak) = (self.http.clone(), cache.clone(), weak.clone());
        self.runtime.spawn(async move {
            let resp = send(&http, &method, &url, &headers, body).await;
            tracing::info!("界面请求返回 {} {url}", resp.status);
            cache.lock().unwrap().insert(id, resp);
            let _ = weak.upgrade_in_event_loop(|inst| bump(&inst, "revision"));
        });
    }

    /// 这个工具读过用户的文件：从此不能联网，防止内容被传出去。标记随工具长期保存。
    fn has_read_files(&self, ui_id: &str) -> bool {
        self.store.tool_data(ui_id).is_ok_and(|d| d.iter().any(|(k, _)| k == READ_FILES))
    }

    /// 弹出系统的选择框，把用户选的文件内容放进响应缓存
    fn pick_file(&self, ui_id: &str, id: String, kinds: String, cache: &Responses, weak: slint::Weak<ComponentInstance>) {
        let (ctx, ui, cache) = (self.clone(), ui_id.to_string(), cache.clone());
        let _ = slint::spawn_local(async move {
            let response = match files::pick(&kinds).await {
                None => Response::new(499, "没有选择文件".into()),
                Some(path) => {
                    // 先打标记再读：标记写不进去就不读
                    if let Err(e) = ctx.store.set_tool_data(&ui, READ_FILES, "1") {
                        Response::new(500, format!("{e:#}"))
                    } else {
                        tracing::info!("界面 {ui} 读取用户选的文件 {}", path.display());
                        let p = path.clone();
                        let picked = ctx.runtime.spawn_blocking(move || files::read(&p)).await;
                        let mut response = match picked.unwrap_or_else(|e| Picked::Failed(e.to_string())) {
                            Picked::Text(text) => Response::new(200, text),
                            Picked::TooLarge => Response::new(413, "文件太大，最多 5 MB".into()),
                            Picked::Binary => Response::new(415, "不是文字文件".into()),
                            Picked::Failed(e) => Response::new(500, e),
                        };
                        response.path = Some(path);
                        response
                    }
                }
            };
            cache.lock().unwrap().insert(id, response);
            if let Some(inst) = weak.upgrade() {
                bump(&inst, "revision");
            }
        });
    }

    fn save_file(&self, id: String, name: String, content: String, cache: &Responses, weak: slint::Weak<ComponentInstance>) {
        let (runtime, cache) = (self.runtime.clone(), cache.clone());
        let _ = slint::spawn_local(async move {
            let response = match files::pick_save(&name).await {
                None => Response::new(499, "没有保存".into()),
                Some(path) => {
                    let p = path.clone();
                    match runtime.spawn_blocking(move || std::fs::write(&p, content)).await {
                        Ok(Ok(())) => {
                            tracing::info!("界面保存了文件 {}", path.display());
                            Response::new(200, path.display().to_string())
                        }
                        Ok(Err(e)) => Response::new(500, e.to_string()),
                        Err(e) => Response::new(500, e.to_string()),
                    }
                }
            };
            cache.lock().unwrap().insert(id, response);
            if let Some(inst) = weak.upgrade() {
                bump(&inst, "revision");
            }
        });
    }

    /// 在后台读取图片，完成后放进 `pictures` 并让引用它的绑定重新求值
    fn load_picture(
        &self,
        source: String,
        pictures: &Rc<RefCell<HashMap<String, Option<slint::Image>>>>,
        weak: slint::Weak<ComponentInstance>,
    ) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let path = source.clone();
        self.runtime.spawn(async move {
            let _ = tx.send(crate::media::load(&path).await);
        });
        let pictures = Rc::downgrade(pictures);
        let _ = slint::spawn_local(async move {
            let frames = match rx.await {
                Ok(Ok(crate::media::Media::Picture(frames))) => frames,
                Ok(Err(e)) => return tracing::warn!("界面里的图片 {source} 加载失败: {e:#}"),
                _ => return tracing::warn!("界面里的图片 {source} 加载失败：不是图片"),
            };
            let (Some(pictures), Some(first)) = (pictures.upgrade(), frames.into_iter().next()) else { return };
            pictures.borrow_mut().insert(source, Some(slint::Image::from_rgba8(first.pixels)));
            if let Some(inst) = weak.upgrade() {
                bump(&inst, "images-loaded");
            }
        });
    }

    /// 给一个界面实例接上 Host 的各个回调；每个界面有自己独立的响应缓存。
    pub fn install(&self, instance: &ComponentInstance, req: &RenderRequest, gesture: Gesture) -> Result<ToolState> {
        let ui_id = req.id.as_str();
        let responses: Responses = Arc::default();
        self.install_doors(instance, ui_id, &responses, gesture)?;

        let ctx = self.clone();
        let weak = instance.as_weak();
        let cache = responses.clone();
        let ui = ui_id.to_string();
        instance.set_global_callback("Host", "fetch", move |args| {
            let [id, method, url, headers, body] = strings::<5>(args);
            ctx.dispatch(&ui, &cache, &weak, id, method, url, headers, body);
            Value::Void
        })?;

        // 补发 init 期间排队的请求
        if let Ok(Value::String(queued)) = instance.get_global_property("Host", "queued") {
            instance.set_global_property("Host", "queued", Value::String(Default::default()))?;
            for entry in queued.as_str().split('\u{1e}').filter(|e| !e.is_empty()) {
                let mut parts = entry.split('\u{1f}').map(str::to_string);
                let mut next = || parts.next().unwrap_or_default();
                let (id, method, url, headers, body) = (next(), next(), next(), next(), next());
                self.dispatch(ui_id, &responses, &instance.as_weak(), id, method, url, headers, body);
            }
        }

        let cache = responses.clone();
        instance.set_global_callback("Host", "status", move |args| {
            let [id] = strings::<1>(args);
            Value::Number(cache.lock().unwrap().get(&id).map_or(0, |r| r.status) as f64)
        })?;

        let cache = responses.clone();
        instance.set_global_callback("Host", "text", move |args| {
            let [id] = strings::<1>(args);
            let text = cache.lock().unwrap().get(&id).map(|r| r.body.clone()).unwrap_or_default();
            Value::String(text.into())
        })?;

        let state = self.state(ui_id);
        let ToolState { values, lists } = state.clone();
        let l = lists.clone();
        instance.set_global_callback("Host", "list", move |args| {
            let [key] = strings::<1>(args);
            Value::Model(l.model(&key).into())
        })?;
        let l = lists.clone();
        instance.set_global_callback("Host", "list-add", move |args| {
            let [key, value] = strings::<2>(args);
            l.add(&key, value);
            Value::Void
        })?;
        let l = lists.clone();
        instance.set_global_callback("Host", "list-set", move |args| {
            let [key, index, value] = strings::<3>(args);
            if let Some(i) = parse_index(&index) {
                l.set(&key, i, value);
            }
            Value::Void
        })?;
        let script_lists = lists.clone();
        instance.set_global_callback("Host", "list-remove", move |args| {
            let [key, index] = strings::<2>(args);
            if let Some(i) = parse_index(&index) {
                lists.remove(&key, i);
            }
            Value::Void
        })?;

        let (v, weak) = (values.clone(), instance.as_weak());
        instance.set_global_callback("Host", "store", move |args| {
            let [key, value] = strings::<2>(args);
            if v.set(key, value)
                && let Some(inst) = weak.upgrade()
            {
                bump(&inst, "data-revision");
            }
            Value::Void
        })?;
        let (v, weak) = (values.clone(), instance.as_weak());
        instance.set_global_callback("Host", "recall", move |args| {
            let [key] = strings::<1>(args);
            depend_on_data(&weak);
            Value::String(v.saved.borrow().get(&key).cloned().unwrap_or_default().into())
        })?;
        self.install_script(instance, req, values, script_lists)?;

        let (ctx, weak, ui) = (self.clone(), instance.as_weak(), ui_id.to_string());
        // None 表示还在加载，或者加载失败
        let pictures: Rc<RefCell<HashMap<String, Option<slint::Image>>>> = Rc::default();
        instance.set_global_callback("Host", "image", move |args| {
            let [source] = strings::<1>(args);
            if let Some(image) = pictures.borrow().get(&source) {
                return Value::Image(image.clone().unwrap_or_default());
            }
            let web = source.starts_with("http://") || source.starts_with("https://");
            if web && ctx.has_read_files(&ui) {
                tracing::warn!("界面 {ui} 读过用户的文件，不能加载网上的图片");
                pictures.borrow_mut().insert(source, None);
            } else if !source.is_empty() {
                pictures.borrow_mut().insert(source.clone(), None);
                ctx.load_picture(source, &pictures, weak.clone());
            }
            Value::Image(Default::default())
        })?;
        instance.set_global_callback("Host", "emoji", |args| {
            let [text] = strings::<1>(args);
            Value::Image(emoji(&text))
        })?;
        instance.set_global_property("Host", "images-ready", Value::Bool(true))?;

        let cache = responses;
        instance.set_global_callback("Host", "json", move |args| {
            let [id, pointer] = strings::<2>(args);
            let guard = cache.lock().unwrap();
            let value = guard
                .get(&id)
                .and_then(|r| r.json.as_ref())
                .and_then(|j| j.pointer(&pointer))
                .map(|v| match v {
                    serde_json::Value::String(s) => s.clone(),
                    serde_json::Value::Null => String::new(),
                    other => other.to_string(),
                })
                .unwrap_or_default();
            Value::String(value.into())
        })?;

        Ok(state)
    }
}

impl HostContext {
    /// 某个工具保存的内容。窗口没打开时也能用，改动直接写进数据库。
    pub fn state(&self, ui_id: &str) -> ToolState {
        let (lists, values): (HashMap<_, _>, HashMap<_, _>) = self
            .saved(ui_id)
            .into_iter()
            .filter(|(k, _)| !is_reserved(k))
            .partition(|(k, _)| k.starts_with(LIST_PREFIX));
        let (store, ui) = (self.store.clone(), ui_id.to_string());
        ToolState {
            values: Rc::new(Values { store: store.clone(), ui: ui.clone(), saved: RefCell::new(values) }),
            lists: Rc::new(Lists { store, ui, saved: RefCell::new(lists), models: RefCell::default() }),
        }
    }

    /// 接上 JavaScript：`Host.run` 在脚本线程执行，结果和改动回到界面线程后再应用
    fn install_script(
        &self,
        instance: &ComponentInstance,
        req: &RenderRequest,
        values: Rc<Values>,
        lists: Rc<Lists>,
    ) -> Result<()> {
        let results: Rc<RefCell<HashMap<String, String>>> = Rc::default();
        let (r, weak) = (results.clone(), instance.as_weak());
        instance.set_global_callback("Host", "result", move |args| {
            let [function] = strings::<1>(args);
            depend_on_data(&weak);
            Value::String(r.borrow().get(&function).cloned().unwrap_or_default().into())
        })?;

        let source = req.script.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let Some(script) = source.map(|s| Script::start(s.to_string())) else { return Ok(()) };
        let runner = Rc::new(Runner {
            ui: req.id.clone(),
            weak: instance.as_weak(),
            script,
            values,
            lists,
            results,
            queue: RefCell::default(),
            busy: Cell::new(false),
        });
        let run = move |function: String, argument: String| runner.push(function, argument);
        let call = run.clone();
        instance.set_global_callback("Host", "run", move |args| {
            let [function, argument] = strings::<2>(args);
            call(function, argument);
            Value::Void
        })?;
        if let Ok(Value::String(queued)) = instance.get_global_property("Host", "queued-runs") {
            instance.set_global_property("Host", "queued-runs", Value::String(Default::default()))?;
            for (function, argument) in queued.split('\u{1e}').filter_map(|e| e.split_once('\u{1f}')) {
                run(function.to_string(), argument.to_string());
            }
        }
        Ok(())
    }

    /// 涉及用户的文件、剪贴板、浏览器，以及到点提醒
    fn install_doors(&self, instance: &ComponentInstance, ui_id: &str, cache: &Responses, gesture: Gesture) -> Result<()> {
        // 没有刚刚的点击或按键，就是代码自己发起的
        let allowed = {
            let ui = ui_id.to_string();
            move |what: &str| {
                let ok = gesture.recent();
                if !ok {
                    tracing::warn!("界面 {ui} 想{what}，但用户没有操作，已忽略");
                }
                ok
            }
        };
        let (ctx, ui, c, weak, ok) = (self.clone(), ui_id.to_string(), cache.clone(), instance.as_weak(), allowed.clone());
        instance.set_global_callback("Host", "pick-file", move |args| {
            let [id, kinds] = strings::<2>(args);
            if ok("选文件") {
                ctx.pick_file(&ui, id, kinds, &c, weak.clone());
            }
            Value::Void
        })?;
        let (ctx, c, weak, ok) = (self.clone(), cache.clone(), instance.as_weak(), allowed.clone());
        instance.set_global_callback("Host", "save-file", move |args| {
            let [id, name, content] = strings::<3>(args);
            if ok("保存文件") {
                ctx.save_file(id, name, content, &c, weak.clone());
            }
            Value::Void
        })?;
        for (callback, full) in [("picked-name", false), ("picked-path", true)] {
            let c = cache.clone();
            instance.set_global_callback("Host", callback, move |args| {
                let [id] = strings::<1>(args);
                let guard = c.lock().unwrap();
                let path = guard.get(&id).and_then(|r| r.path.as_deref());
                let text = match (path, full) {
                    (Some(p), true) => p.display().to_string(),
                    (Some(p), false) => p.file_name().unwrap_or_default().to_string_lossy().into_owned(),
                    (None, _) => String::new(),
                };
                Value::String(text.into())
            })?;
        }
        let ok = allowed.clone();
        instance.set_global_callback("Host", "copy", move |args| {
            let [text] = strings::<1>(args);
            if ok("写剪贴板")
                && let Err(e) = arboard::Clipboard::new().and_then(|mut c| c.set_text(text))
            {
                tracing::warn!("写剪贴板失败: {e}");
            }
            Value::Void
        })?;
        let (ctx, ui) = (self.clone(), ui_id.to_string());
        instance.set_global_callback("Host", "open-url", move |args| {
            let [url] = strings::<1>(args);
            let web = url.starts_with("https://") || url.starts_with("http://");
            // 网址里也能夹带内容，读过文件的工具同样不行
            if !web || ctx.has_read_files(&ui) {
                tracing::warn!("界面 {ui} 不能打开 {url}");
            } else if allowed("打开网址") {
                crate::ui::open_url(&url);
            }
            Value::Void
        })?;

        let (store, ui, weak) = (self.store.clone(), ui_id.to_string(), instance.as_weak());
        instance.set_global_callback("Host", "remind", move |args| {
            let [key, seconds, text] = strings::<3>(args);
            let seconds = seconds.parse::<f64>().unwrap_or(0.0) as i64;
            let full = store.reminder(&ui, &key).is_ok_and(|(n, old)| n >= MAX_REMINDERS && old.is_none());
            if !(1..=MAX_REMIND_SECS).contains(&seconds) || text.trim().is_empty() || full {
                tracing::warn!("界面 {ui} 的提醒不合法，已忽略: {seconds} 秒 {text}");
                return Value::Void;
            }
            let text: String = text.trim().chars().take(200).collect();
            match store.set_reminder(&ui, &key, chrono::Utc::now().timestamp() + seconds, &text) {
                Ok(()) => crate::ui::reminders_changed(),
                Err(e) => tracing::warn!("保存提醒失败: {e:#}"),
            }
            if let Some(inst) = weak.upgrade() {
                bump(&inst, "data-revision");
            }
            Value::Void
        })?;
        let (store, ui, weak) = (self.store.clone(), ui_id.to_string(), instance.as_weak());
        instance.set_global_callback("Host", "cancel-reminder", move |args| {
            let [key] = strings::<1>(args);
            if let Err(e) = store.cancel_reminder(&ui, &key) {
                tracing::warn!("取消提醒失败: {e:#}");
            }
            if let Some(inst) = weak.upgrade() {
                bump(&inst, "data-revision");
            }
            Value::Void
        })?;
        let (store, ui, weak) = (self.store.clone(), ui_id.to_string(), instance.as_weak());
        instance.set_global_callback("Host", "seconds-left", move |args| {
            let [key] = strings::<1>(args);
            depend_on_data(&weak);
            let due = store.reminder(&ui, &key).ok().and_then(|(_, due)| due);
            Value::Number(due.map_or(0, |d| (d - chrono::Utc::now().timestamp()).max(0)) as f64)
        })?;
        Ok(())
    }
}

/// 依次执行脚本调用：前一次的改动应用之后，才取下一次的内容快照，连续操作不会互相覆盖。
struct Runner {
    ui: String,
    weak: slint::Weak<ComponentInstance>,
    script: Script,
    values: Rc<Values>,
    lists: Rc<Lists>,
    results: Rc<RefCell<HashMap<String, String>>>,
    queue: RefCell<VecDeque<(String, String)>>,
    busy: Cell<bool>,
}

impl Runner {
    fn push(self: &Rc<Self>, function: String, argument: String) {
        {
            let mut queue = self.queue.borrow_mut();
            // 触发得比执行快（比如每打一个字就算一次）：保留最新的，挤掉前一个还没执行的
            if queue.len() >= MAX_PENDING_RUNS {
                queue.pop_back();
            }
            queue.push_back((function, argument));
        }
        if !self.busy.replace(true) {
            self.set("running", Value::Bool(true));
            let runner = self.clone();
            let _ = slint::spawn_local(async move { runner.drain().await });
        }
    }

    async fn drain(&self) {
        loop {
            let next = self.queue.borrow_mut().pop_front();
            let Some((function, argument)) = next else { break };
            let data = Data { values: self.values.saved.borrow().clone(), lists: self.lists.all() };
            let outcome = self.script.call(function.clone(), argument, data).await;
            let error = match outcome.unwrap_or_else(|_| Err("脚本引擎已停止".into())) {
                Ok(o) => {
                    for (k, v) in o.values {
                        self.values.set(k, v);
                    }
                    for (k, items) in o.lists {
                        self.lists.replace(&k, items);
                    }
                    self.results.borrow_mut().insert(function, o.text);
                    String::new()
                }
                Err(e) => {
                    tracing::warn!("界面 {} 的脚本 {function} 出错: {e}", self.ui);
                    e
                }
            };
            self.set("script-error", Value::String(error.into()));
            if let Some(inst) = self.weak.upgrade() {
                bump(&inst, "data-revision");
            }
        }
        self.busy.set(false);
        self.set("running", Value::Bool(false));
    }

    fn set(&self, property: &str, value: Value) {
        if let Some(inst) = self.weak.upgrade() {
            let _ = inst.set_global_property("Host", property, value);
        }
    }
}

/// 一个工具保存的全部内容
#[derive(Clone)]
pub struct ToolState {
    pub values: Rc<Values>,
    pub lists: Rc<Lists>,
}

impl ToolState {
    pub fn to_json(&self) -> String {
        let lists: BTreeMap<_, _> = self.lists.all().into_iter().collect();
        let values: BTreeMap<_, _> = self.values.saved.borrow().clone().into_iter().collect();
        serde_json::json!({ "values": values, "lists": lists }).to_string()
    }
}

/// 把 `Host` 的某个计数加一，引用了它的绑定会重新求值
pub fn bump(instance: &ComponentInstance, property: &str) {
    let n = match instance.get_global_property("Host", property) {
        Ok(Value::Number(n)) => n,
        _ => 0.0,
    };
    let _ = instance.set_global_property("Host", property, Value::Number(n + 1.0));
}

/// 在回调里读一下 `data-revision`：正在求值的绑定就依赖上了它，内容变化时自动刷新
fn depend_on_data(weak: &slint::Weak<ComponentInstance>) {
    if let Some(inst) = weak.upgrade() {
        let _ = inst.get_global_property("Host", "data-revision");
    }
}

/// 程序自己用的键，界面和脚本都不能读写
fn is_reserved(key: &str) -> bool {
    key.starts_with("sys:")
}

/// 单项内容
pub struct Values {
    store: Rc<Store>,
    ui: String,
    saved: RefCell<HashMap<String, String>>,
}

impl Values {
    pub fn get(&self, key: &str) -> String {
        self.saved.borrow().get(key).cloned().unwrap_or_default()
    }

    /// 返回内容是否真的变了
    pub fn set(&self, key: String, value: String) -> bool {
        let mut saved = self.saved.borrow_mut();
        if saved.get(&key).map_or("", String::as_str) == value {
            return false;
        }
        let full = saved.len() >= MAX_KEYS && !saved.contains_key(&key);
        if value.chars().count() > MAX_VALUE_CHARS || full || is_reserved(&key) || key.starts_with(LIST_PREFIX) {
            tracing::warn!("界面 {} 不能保存 {key}：内容太多或键名不允许", self.ui);
            return false;
        }
        if let Err(e) = self.store.set_tool_data(&self.ui, &key, &value) {
            tracing::warn!("保存界面 {} 的内容失败: {e:#}", self.ui);
        }
        saved.insert(key, value);
        true
    }
}

const READ_FILES: &str = "sys:read-files";
const NO_NETWORK: &str = "这个工具读过用户的文件，为了防止内容外传，不能再联网";
const MAX_PENDING_RUNS: usize = 8;
const MAX_REMINDERS: i64 = 50;
const MAX_REMIND_SECS: i64 = 366 * 24 * 3600;

/// 列表存成一项 JSON 数组，键加前缀，不和 `Host.store` 的键混在一起
const LIST_PREFIX: &str = "list:";

/// 一个界面里长期保存的列表。同一个键始终是同一个模型，改动会直接反映到界面。
pub struct Lists {
    store: Rc<Store>,
    ui: String,
    saved: RefCell<HashMap<String, String>>,
    models: RefCell<HashMap<String, Rc<VecModel<Value>>>>,
}

impl Lists {
    fn model(&self, key: &str) -> Rc<VecModel<Value>> {
        let load = || {
            let json = self.saved.borrow_mut().remove(&format!("{LIST_PREFIX}{key}")).unwrap_or_default();
            let items: Vec<String> = serde_json::from_str(&json).unwrap_or_default();
            Rc::new(VecModel::from_iter(items.into_iter().map(|s| Value::String(s.into()))))
        };
        self.models.borrow_mut().entry(key.to_string()).or_insert_with(load).clone()
    }

    fn change(&self, key: &str, f: impl FnOnce(&VecModel<Value>)) {
        let model = self.model(key);
        f(&model);
        let items = to_strings(&model);
        let json = if items.is_empty() { String::new() } else { serde_json::to_string(&items).unwrap_or_default() };
        if let Err(e) = self.store.set_tool_data(&self.ui, &format!("{LIST_PREFIX}{key}"), &json) {
            tracing::warn!("保存界面 {} 的列表失败: {e:#}", self.ui);
        }
    }

    pub fn len(&self, key: &str) -> usize {
        self.model(key).row_count()
    }

    pub fn add(&self, key: &str, value: String) {
        self.change(key, |m| {
            if m.row_count() < MAX_LIST_ITEMS && value.chars().count() <= MAX_VALUE_CHARS {
                m.push(Value::String(value.into()));
            }
        });
    }

    pub fn set(&self, key: &str, index: usize, value: String) {
        self.change(key, |m| {
            if index < m.row_count() {
                m.set_row_data(index, Value::String(value.into()));
            }
        });
    }

    pub fn remove(&self, key: &str, index: usize) {
        self.change(key, |m| {
            if index < m.row_count() {
                m.remove(index);
            }
        });
    }

    /// 脚本给出的整个新列表
    fn replace(&self, key: &str, mut items: Vec<String>) {
        items.truncate(MAX_LIST_ITEMS);
        items.iter_mut().filter(|i| i.len() > MAX_VALUE_CHARS).for_each(|i| *i = i.chars().take(MAX_VALUE_CHARS).collect());
        self.change(key, |m| m.set_vec(items.into_iter().map(|s| Value::String(s.into())).collect::<Vec<_>>()));
    }

    /// 全部列表的内容（给脚本的快照）
    fn all(&self) -> HashMap<String, Vec<String>> {
        let keys: Vec<String> = self.saved.borrow().keys().map(|k| k[LIST_PREFIX.len()..].to_string()).collect();
        keys.iter().for_each(|k| drop(self.model(k)));
        self.models.borrow().iter().map(|(k, m)| (k.clone(), to_strings(m))).collect()
    }
}

fn to_strings(model: &VecModel<Value>) -> Vec<String> {
    model.iter().map(|v| if let Value::String(s) = v { s.to_string() } else { String::new() }).collect()
}

/// Slint 传来的数字可能带小数点
fn parse_index(text: &str) -> Option<usize> {
    text.parse::<f64>().ok().filter(|i| *i >= 0.0).map(|i| i as usize)
}

/// emoji 的图片，画过的缓存起来（只在主线程使用）
fn emoji(text: &str) -> slint::Image {
    thread_local! {
        static CACHE: RefCell<HashMap<String, slint::Image>> = RefCell::default();
    }
    if let Some(image) = CACHE.with_borrow(|c| c.get(text).cloned()) {
        return image;
    }
    let image = crate::platform::draw_emoji(text).map_or_else(Default::default, |b| {
        slint::Image::from_rgba8_premultiplied(slint::SharedPixelBuffer::clone_from_slice(&b.rgba, b.size, b.size))
    });
    CACHE.with_borrow_mut(|c| {
        // 每张约 256 KB，攒太多就清掉重来
        if c.len() >= 64 {
            c.clear();
        }
        c.insert(text.to_string(), image.clone());
    });
    image
}

async fn send(http: &reqwest::Client, method: &str, url: &str, headers: &str, body: String) -> Response {
    let method = reqwest::Method::from_bytes(method.trim().to_uppercase().as_bytes()).unwrap_or(reqwest::Method::GET);
    let mut req = http.request(method, url).timeout(std::time::Duration::from_secs(20));
    if let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(headers) {
        for (k, v) in map {
            if let Some(v) = v.as_str() {
                req = req.header(k, v);
            }
        }
    }
    if !body.is_empty() {
        req = req.body(body);
    }
    match req.send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            Response::new(status, body)
        }
        Err(e) => {
            tracing::warn!("界面请求失败 {url}: {e}");
            Response::new(0, e.to_string())
        }
    }
}

/// 取前 N 个参数为字符串
fn strings<const N: usize>(args: &[Value]) -> [String; N] {
    std::array::from_fn(|i| match args.get(i) {
        Some(Value::String(s)) => SharedString::as_str(s).to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    })
}
