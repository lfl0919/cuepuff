//! 语音输入：按住快捷键录音，松开后用本地 Whisper 转成文字。音频只在内存里处理，不落盘、不上传。

mod model;
mod recorder;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use tokio_util::sync::CancellationToken;
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

use crate::idle::IdleSlot;
pub use model::{DEFAULT_SOURCE, VoiceModel};
pub use recorder::{MAX_SECONDS, Recorder, read_wav};

/// 比这更安静就认为没有人说话（Whisper 对着静音会编造文字）
const SILENCE_RMS: f32 = 0.002;
/// 引导输出简体中文和标点
const PROMPT_ZH: &str = "以下是普通话的句子，请使用简体中文。";

struct Download {
    model: VoiceModel,
    done: Arc<AtomicU64>,
    cancel: CancellationToken,
}

struct Engine {
    model: VoiceModel,
    ctx: WhisperContext,
}

pub struct Voice {
    models_dir: PathBuf,
    runtime: tokio::runtime::Handle,
    download: Arc<Mutex<Option<Download>>>,
    /// 已加载的模型。按住说话时才加载，闲置一段时间后自动释放。
    engine: IdleSlot<Engine>,
}

impl Voice {
    pub fn new(models_dir: PathBuf, idle: Option<Duration>, runtime: tokio::runtime::Handle) -> Self {
        // 接管 whisper.cpp 的日志，否则它会直接往终端打印大量信息
        whisper_rs::install_logging_hooks();
        let engine = IdleSlot::new("语音模型", idle, runtime.clone());
        Self { models_dir, runtime, download: Arc::default(), engine }
    }

    /// 修改闲置多久后释放模型
    pub fn set_idle_limit(&self, idle: Option<Duration>) {
        self.engine.set_limit(idle);
    }

    pub fn is_ready(&self, model: VoiceModel) -> bool {
        model.is_ready(&self.models_dir)
    }

    /// 正在下载时返回进度（0～100）
    pub fn download_percent(&self, model: VoiceModel) -> Option<u64> {
        let download = self.download.lock().unwrap();
        let d = download.as_ref().filter(|d| d.model == model)?;
        Some(d.done.load(Ordering::Relaxed) * 100 / model.size())
    }

    /// 在后台下载模型；已经在下载同一个模型时返回 false。结束后调用 `on_done`（主动取消时不调用）。
    pub fn start_download(
        &self,
        model: VoiceModel,
        source: String,
        on_done: impl FnOnce(Result<()>) + Send + 'static,
    ) -> bool {
        let mut slot = self.download.lock().unwrap();
        if let Some(d) = slot.as_ref() {
            if d.model == model {
                return false;
            }
            d.cancel.cancel(); // 换了模型：停掉旧的，已下载的部分保留，以后可以续传
        }
        let done = Arc::new(AtomicU64::new(0));
        let cancel = CancellationToken::new();
        *slot = Some(Download { model, done: done.clone(), cancel: cancel.clone() });
        drop(slot);

        let (dir, slot) = (self.models_dir.clone(), self.download.clone());
        self.runtime.spawn(async move {
            tracing::info!("开始下载语音模型 {model:?}（{} MB）", model.size() / 1_000_000);
            let progress = |bytes| done.store(bytes, Ordering::Relaxed);
            tokio::select! {
                () = cancel.cancelled() => {}
                result = model::download(model, &dir, &source, progress) => {
                    slot.lock().unwrap().take_if(|d| d.model == model);
                    on_done(result);
                }
            }
        });
        true
    }

    /// 提前在后台加载模型：用户说话的同时加载，松开时就能直接识别。
    /// 刚加载时先空跑一次：全新安装后第一次推理要编译 GPU 程序，耗时好几秒。
    pub fn preload(&self, model: VoiceModel) {
        let (engine, dir) = (self.engine.clone(), self.models_dir.clone());
        self.runtime.spawn_blocking(move || {
            engine.with(|engine| {
                if engine.as_ref().is_some_and(|e| e.model == model) {
                    return;
                }
                let started = std::time::Instant::now();
                let hum: Vec<f32> = (0..recorder::SAMPLE_RATE).map(|i| (i as f32 * 0.05).sin() * 0.01).collect();
                match ensure_loaded(engine, model, &dir).and_then(|ctx| recognize(ctx, &hum, "zh")) {
                    Ok(_) => tracing::debug!("语音模型预热用时 {:?}", started.elapsed()),
                    Err(e) => tracing::warn!("{e:#}"),
                }
            });
        });
    }

    /// 结束录音并转成文字。没有听到说话时返回 None。
    pub fn transcribe(
        &self,
        recorder: Recorder,
        model: VoiceModel,
        language: String,
        on_done: impl FnOnce(Result<Option<String>>) + Send + 'static,
    ) {
        let (engine, dir) = (self.engine.clone(), self.models_dir.clone());
        self.runtime.spawn(async move {
            let result = async {
                let samples = recorder.finish().await?;
                tokio::task::spawn_blocking(move || {
                    let started = std::time::Instant::now();
                    let text = engine.with(|engine| {
                        let ctx = ensure_loaded(engine, model, &dir)?;
                        recognize(ctx, &samples, &language)
                    })?;
                    tracing::debug!(
                        "语音识别：{:.1}s 音频，用时 {:?}，结果 {text:?}",
                        samples.len() as f32 / recorder::SAMPLE_RATE as f32,
                        started.elapsed()
                    );
                    Ok(text)
                })
                .await?
            }
            .await;
            on_done(result);
        });
    }

    /// 释放模型。退出前必须调用，否则 Metal 后端会在进程退出时断言失败。
    pub fn unload(&self) {
        self.engine.clear();
    }
}

fn ensure_loaded<'a>(slot: &'a mut Option<Engine>, model: VoiceModel, dir: &Path) -> Result<&'a WhisperContext> {
    if slot.as_ref().is_none_or(|e| e.model != model) {
        *slot = None; // 先释放旧模型，避免同时占两份内存
        let started = std::time::Instant::now();
        let ctx = WhisperContext::new_with_params(model.path(dir), WhisperContextParameters::default())
            .context("加载语音模型失败")?;
        tracing::debug!("加载语音模型 {model:?} 用时 {:?}", started.elapsed());
        *slot = Some(Engine { model, ctx });
    }
    Ok(&slot.as_ref().expect("刚刚加载").ctx)
}

fn recognize(ctx: &WhisperContext, samples: &[f32], language: &str) -> Result<Option<String>> {
    if recorder::peak_rms(samples) < SILENCE_RMS {
        return Ok(None);
    }
    // Whisper 不处理短于 1 秒的音频，末尾补静音
    let mut audio = samples.to_vec();
    audio.resize(audio.len().max(recorder::SAMPLE_RATE as usize * 5 / 4), 0.0);

    let mut params = FullParams::new(SamplingStrategy::BeamSearch { beam_size: 5, patience: -1.0 });
    params.set_language(Some(language));
    if language == "zh" {
        params.set_initial_prompt(PROMPT_ZH);
    }
    params.set_n_threads(std::thread::available_parallelism().map_or(4, |n| n.get().min(8)) as i32);
    params.set_suppress_nst(true);
    params.set_no_timestamps(true);
    params.set_print_special(false);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);

    let mut state = ctx.create_state().context("初始化语音识别失败")?;
    state.full(params, &audio).context("语音识别失败")?;
    let text: String = state
        .as_iter()
        .filter(|s| s.no_speech_probability() < 0.8)
        .map(|s| s.to_str_lossy().map(|t| t.into_owned()).unwrap_or_default())
        .collect();
    Ok(clean(&text))
}

/// 去掉空白，并过滤 Whisper 在没听清时常见的编造内容
fn clean(text: &str) -> Option<String> {
    let text = text.trim();
    // 只看开头：用户真的可能说「回答请使用简体中文」这类话
    let hallucinated = ["以下是普通话的句子", "请不吝点赞", "字幕由", "字幕by", "明镜与点点栏目"];
    let has_words = text.chars().any(char::is_alphanumeric);
    // 只有底噪时会把引导语的一部分原样「听」出来
    let bare = text.trim_end_matches(|c: char| !c.is_alphanumeric());
    let echo = bare.chars().count() >= 5 && PROMPT_ZH.contains(bare);
    (has_words && !echo && !hallucinated.iter().any(|h| text.starts_with(h))).then(|| text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_filters_noise() {
        assert_eq!(clean(" 打开计算器。 ").as_deref(), Some("打开计算器。"));
        assert_eq!(clean(" 。…"), None);
        assert_eq!(clean("请使用简体中文。"), None);
        assert!(clean("回答请使用简体中文").is_some());
        assert_eq!(clean("以下是普通话的句子，请使用简体中文。"), None);
        assert_eq!(clean("请不吝点赞 订阅 转发 打赏支持明镜与点点栏目"), None);
    }

    /// 真实下载并识别系统合成的中文语音。模型放在 /tmp/desk-agent-models，重复运行不会重新下载。
    /// 手动运行：cargo test recognize_synthesized -- --ignored --nocapture
    #[cfg(target_os = "macos")]
    #[tokio::test]
    #[ignore]
    async fn recognize_synthesized() {
        whisper_rs::install_logging_hooks();
        let dir = PathBuf::from("/tmp/desk-agent-models");
        let model = VoiceModel::Small;
        if !model.is_ready(&dir) {
            model::download(model, &dir, DEFAULT_SOURCE, |_| {}).await.unwrap();
        }
        let mut engine = None;
        for (i, text) in ["打开计算器", "帮我用浏览器搜索明天北京的天气", "把 Chrome 切到前台，然后打开设置页面"].iter().enumerate() {
            let wav = format!("/tmp/desk-agent-voice-{i}.wav");
            let args = ["-v", "Tingting", "-o", &wav, "--data-format=LEI16@22050", text];
            assert!(std::process::Command::new("say").args(args).status().unwrap().success());
            let samples = read_wav(Path::new(&wav)).unwrap();
            let started = std::time::Instant::now();
            let ctx = ensure_loaded(&mut engine, model, &dir).unwrap();
            let heard = recognize(ctx, &samples, "zh").unwrap();
            println!("说：{text}\n听：{heard:?}（{:?}）", started.elapsed());
            assert!(heard.is_some());
        }
        let ctx = &engine.as_ref().unwrap().ctx;
        assert_eq!(recognize(ctx, &vec![0.0; 32_000], "zh").unwrap(), None);
        // 只有底噪、没有人说话
        let mut seed = 1u32;
        let noise: Vec<f32> = (0..48_000)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed as f32 / u32::MAX as f32 - 0.5) * 0.02
            })
            .collect();
        assert_eq!(recognize(ctx, &noise, "zh").unwrap(), None);
    }
}
