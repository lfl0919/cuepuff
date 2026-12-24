//! 工具里的 JavaScript：只负责 Slint 不擅长的逻辑（循环、文字解析、算法），不碰界面。
//!
//! 每个带脚本的界面有一个自己的线程和 QuickJS 引擎，界面关掉就结束。脚本里没有文件、网络、定时器，
//! 只能通过 `host` 读写这个工具自己保存的内容。读到的是调用那一刻的快照，改动随结果一起交回界面线程，
//! 所以脚本再慢也不会卡住界面。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use rquickjs::context::EvalOptions;
use rquickjs::{CatchResultExt, Context, Ctx, Function, Runtime};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

/// 一次调用最多运行多久
const TIME_LIMIT: Duration = Duration::from_secs(5);
/// 检查脚本时最多运行多久（在界面线程等待，要短）
const CHECK_LIMIT: Duration = Duration::from_millis(800);
const MEMORY_LIMIT: usize = 64 * 1024 * 1024;
const THREAD_STACK: usize = 4 * 1024 * 1024;
const JS_STACK: usize = 1024 * 1024;

const BOOTSTRAP: &str = r#"
globalThis.console = { log() {}, warn() {}, error() {} };
globalThis.__call = function (name, argument, json) {
    const data = JSON.parse(json), values = {}, lists = {};
    globalThis.host = {
        get: (k) => values[k] ?? data.values[k] ?? "",
        set: (k, v) => { values[k] = v == null ? "" : typeof v === "string" ? v : JSON.stringify(v); },
        list: (k) => [...(lists[k] ?? data.lists[k] ?? [])],
        setList: (k, items) => {
            lists[k] = Array.from(items, (v) => v == null ? "" : typeof v === "string" ? v : JSON.stringify(v));
        },
    };
    let f;
    try { f = (0, eval)(name); } catch { }
    if (typeof f !== "function") throw new Error(`脚本里没有函数 ${name}`);
    const r = f(argument);
    if (r && typeof r.then === "function") throw new Error("不支持 async 和 Promise，请写成普通函数");
    const text = r == null ? "" : typeof r === "string" ? r : JSON.stringify(r);
    return JSON.stringify({ text, values, lists });
};
"#;

/// 工具保存的内容
#[derive(Debug, Clone, Default, Serialize)]
pub struct Data {
    pub values: HashMap<String, String>,
    pub lists: HashMap<String, Vec<String>>,
}

/// 一次调用的结果，以及脚本改动过的内容
#[derive(Debug, Default, Deserialize)]
pub struct Outcome {
    pub text: String,
    pub values: HashMap<String, String>,
    pub lists: HashMap<String, Vec<String>>,
}

struct Job {
    function: String,
    argument: String,
    data: Data,
    reply: oneshot::Sender<Result<Outcome, String>>,
}

pub struct Script {
    jobs: mpsc::Sender<Job>,
}

impl Script {
    pub fn start(source: String) -> Self {
        let (jobs, rx) = mpsc::channel::<Job>();
        let run = move || {
            let engine = Engine::new(&source, TIME_LIMIT);
            for job in rx {
                let result = match &engine {
                    Ok(e) => e.call(&job.function, &job.argument, &job.data),
                    Err(e) => Err(e.clone()),
                };
                let _ = job.reply.send(result);
            }
        };
        if let Err(e) = std::thread::Builder::new().name("tool-script".into()).stack_size(THREAD_STACK).spawn(run) {
            tracing::error!("启动脚本线程失败: {e}");
        }
        Self { jobs }
    }

    pub fn call(&self, function: String, argument: String, data: Data) -> oneshot::Receiver<Result<Outcome, String>> {
        let (reply, rx) = oneshot::channel();
        // 线程没了时 reply 随 Job 一起丢弃，接收端会得到错误
        let _ = self.jobs.send(Job { function, argument, data, reply });
        rx
    }
}

/// 检查脚本能否加载，以及界面里调用的函数是否都存在。返回给模型看的错误。
pub fn check(source: &str, ui_code: &str) -> Result<(), String> {
    let (source, functions) = (source.to_string(), called_functions(ui_code));
    let run = move || {
        let engine = Engine::new(&source, CHECK_LIMIT)?;
        let missing: Vec<String> = functions.into_iter().filter(|f| !engine.has_function(f)).collect();
        if missing.is_empty() { Ok(()) } else { Err(format!("脚本里没有这些函数：{}", missing.join("、"))) }
    };
    std::thread::Builder::new()
        .stack_size(THREAD_STACK)
        .spawn(run)
        .map_err(|e| e.to_string())?
        .join()
        .unwrap_or_else(|_| Err("脚本引擎崩溃".into()))
}

/// 界面代码里 `Host.run("函数名"` 用到的函数
fn called_functions(code: &str) -> Vec<String> {
    let mut names: Vec<String> = code
        .split("Host.run(")
        .skip(1)
        .filter_map(|rest| rest.trim_start().strip_prefix('"')?.split_once('"').map(|(name, _)| name.to_string()))
        .collect();
    names.sort();
    names.dedup();
    names
}

fn is_identifier(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '$')
}

struct Engine {
    context: Context,
    /// 必须比 context 活得久
    _runtime: Runtime,
    started: Instant,
    /// 超过这个时刻（相对 started 的毫秒数）就中断
    deadline: Arc<AtomicU64>,
    limit: Duration,
}

impl Engine {
    fn new(source: &str, limit: Duration) -> Result<Self, String> {
        let runtime = Runtime::new().map_err(|e| e.to_string())?;
        runtime.set_memory_limit(MEMORY_LIMIT);
        runtime.set_max_stack_size(JS_STACK);
        let started = Instant::now();
        let deadline = Arc::new(AtomicU64::new(u64::MAX));
        let d = deadline.clone();
        runtime.set_interrupt_handler(Some(Box::new(move || {
            started.elapsed().as_millis() as u64 > d.load(Ordering::Relaxed)
        })));
        let context = Context::full(&runtime).map_err(|e| e.to_string())?;
        let engine = Self { context, _runtime: runtime, started, deadline, limit };
        engine.timed(|ctx| {
            ctx.eval::<(), _>(BOOTSTRAP).catch(ctx).map_err(|e| e.to_string())?;
            let mut options = EvalOptions::default();
            options.filename = Some("script.js".into());
            // 模型的代码不一定符合严格模式
            options.strict = false;
            ctx.eval_with_options::<(), _>(source, options).catch(ctx).map_err(|e| e.to_string())
        })?;
        Ok(engine)
    }

    /// 限时执行
    fn timed<R>(&self, f: impl FnOnce(&Ctx<'_>) -> Result<R, String>) -> Result<R, String> {
        let end = self.started.elapsed() + self.limit;
        self.deadline.store(end.as_millis() as u64, Ordering::Relaxed);
        let result = self.context.with(|ctx| f(&ctx));
        self.deadline.store(u64::MAX, Ordering::Relaxed);
        match result {
            Err(_) if self.started.elapsed() > end => {
                Err(format!("脚本运行超过 {:.1} 秒，已停止。检查有没有死循环", self.limit.as_secs_f32()))
            }
            Err(e) => Err(e.trim().to_string()),
            ok => ok,
        }
    }

    fn has_function(&self, name: &str) -> bool {
        is_identifier(name)
            && self
                .timed(|ctx| ctx.eval::<bool, _>(format!("typeof {name} === 'function'")).map_err(|e| e.to_string()))
                .unwrap_or(false)
    }

    fn call(&self, function: &str, argument: &str, data: &Data) -> Result<Outcome, String> {
        // 名字会交给 eval 求值，只允许普通标识符
        if !is_identifier(function) {
            return Err(format!("函数名不对：{function}"));
        }
        let data = serde_json::to_string(data).map_err(|e| e.to_string())?;
        let json = self.timed(|ctx| {
            let call: Function = ctx.globals().get("__call").map_err(|e| e.to_string())?;
            call.call::<_, String>((function, argument, data)).catch(ctx).map_err(|e| e.to_string())
        })?;
        serde_json::from_str(&json).map_err(|e| format!("脚本结果格式不对：{e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine(source: &str) -> Engine {
        Engine::new(source, Duration::from_millis(300)).unwrap()
    }

    #[test]
    fn computes_and_returns_changes() {
        let e = engine(
            r#"
            const top = (log) => {
                const count = {};
                for (const line of log.split("\n")) {
                    const m = line.match(/ERROR (\S+)/);
                    if (m) count[m[1]] = (count[m[1]] || 0) + 1;
                }
                const rows = Object.entries(count).sort((a, b) => b[1] - a[1]).map(([k, n]) => `${k}: ${n}`);
                host.setList("result", rows);
                host.set("runs", Number(host.get("runs") || 0) + 1);
                return { total: rows.length, first: host.list("result")[0], old: host.list("旧") };
            };
            function plain(x) { return x + "！"; }
            "#,
        );
        let data = Data {
            values: HashMap::from([("runs".into(), "4".into())]),
            lists: HashMap::from([("旧".into(), vec!["保留".into()])]),
        };
        let out = e.call("top", "ERROR /a\nok\nERROR /b\nERROR /b", &data).unwrap();
        assert_eq!(out.text, r#"{"total":2,"first":"/b: 2","old":["保留"]}"#);
        assert_eq!(out.lists["result"], ["/b: 2", "/a: 1"]);
        assert_eq!((out.values["runs"].as_str(), out.lists.len()), ("5", 1));
        // 引号、换行、中文、emoji 原样进出
        assert_eq!(e.call("plain", "\"a\"\\n\n😀", &Data::default()).unwrap().text, "\"a\"\\n\n😀！");
    }

    #[test]
    fn expenses_example_works() {
        let e = engine(include_str!("../../examples/expenses.js"));
        let csv = "日期,分类,金额\r\n12-01,餐饮,30.5\r\n12-02,交通,8\r\n12-03,餐饮,69.5\r\n坏行\r\n";
        let out = e.call("summarize", csv, &Data::default()).unwrap();
        assert_eq!(out.values["title"], "共 108.00 元，2 类");
        assert_eq!(out.lists["rows"], ["餐饮  100.00 元", "交通  8.00 元"]);
        assert_eq!(out.lists["share"], ["1", "0.08"]);
        assert!(e.call("summarize", "乱七八糟", &Data::default()).unwrap_err().contains("三列"));
    }

    #[test]
    fn runaway_scripts_are_stopped() {
        let e = engine("function loop() { while (true) {} } function eat() { const a = []; for (;;) a.push('x'.repeat(1e6) + a.length); } function deep() { return deep(); } function ok() { return 1; }");
        let started = Instant::now();
        assert!(e.call("loop", "", &Data::default()).unwrap_err().contains("死循环"));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(e.call("eat", "", &Data::default()).is_err());
        assert!(e.call("deep", "", &Data::default()).is_err());
        // 出过错之后还能继续用
        assert_eq!(e.call("ok", "", &Data::default()).unwrap().text, "1");
    }

    #[test]
    fn has_no_way_out() {
        let e = engine("function probe() { return ['require', 'process', 'fetch', 'std', 'os', 'setTimeout', 'XMLHttpRequest', 'Deno'].filter(n => { try { return typeof (0, eval)(n) !== 'undefined'; } catch { return false; } }).join(); } async function later() {}");
        assert_eq!(e.call("probe", "", &Data::default()).unwrap().text, "");
        assert!(e.call("later", "", &Data::default()).unwrap_err().contains("async"));
        assert!(e.call("probe()", "", &Data::default()).is_err());
    }

    #[test]
    fn check_reports_useful_errors() {
        let ui = r#"clicked => { Host.run("sum", "1"); Host.run( "gone", ""); }"#;
        assert_eq!(called_functions(ui), ["gone", "sum"]);
        assert!(check("function sum() {} function gone() {}", ui).is_ok());
        assert!(check("function sum() {}", ui).unwrap_err().contains("gone"));
        let err = check("function sum() {\n  let a = ;\n}", "").unwrap_err();
        assert!(err.contains("script.js:2"), "{err}");
        assert!(check("while (true) {}", "").unwrap_err().contains("超过"));
    }
}
