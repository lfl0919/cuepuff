//! 按住说话：短按唤起键切换输入条，按住则录音，松开后转成文字并发送。

use std::path::PathBuf;
use std::time::Duration;

use super::{APP, App, post};
use crate::VoiceState;
use crate::platform::{self, Microphone};
use crate::voice::{MAX_SECONDS, Recorder, read_wav};

/// 按住超过这个时间算「说话」，更短算「短按」
const HOLD: Duration = Duration::from_millis(300);
/// 识别出的文字在输入条里停留一下再发送，听错了可以按 Esc 取消
const PREVIEW: Duration = Duration::from_millis(800);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Phase {
    #[default]
    Idle,
    /// 唤起键已按下，还不知道是短按还是说话
    Pressed { was_open: bool },
    Recording,
    /// 正在转文字，或文字已显示、即将发送
    Transcribing,
}

/// 事件循环结束后调用：释放语音模型
pub fn release_voice() {
    APP.with(|a| {
        if let Some(app) = a.borrow().as_ref() {
            app.voice.unload();
        }
    });
}

impl App {
    pub(super) fn toggle_pressed(&self) {
        // 任务进行中也可以唤起，用来插话；只有等待危险操作确认时不行，要先回答那个问题。
        // 识别中的结果马上就会发送，也不打断
        if self.state.borrow().pending_confirm.is_some() || self.state.borrow().voice != Phase::Idle {
            return;
        }
        let was_open = self.input_open();
        if !was_open {
            self.open_input();
        }
        self.state.borrow_mut().voice = Phase::Pressed { was_open };
        if self.cfg.borrow().voice.enabled {
            self.hold_timer.start(slint::TimerMode::SingleShot, HOLD, || post(|app| app.begin_recording()));
        }
    }

    pub(super) fn toggle_released(&self) {
        self.hold_timer.stop();
        let phase = self.state.borrow().voice;
        match phase {
            Phase::Pressed { was_open } => {
                self.state.borrow_mut().voice = Phase::Idle;
                if was_open && self.input_open() {
                    self.close_input();
                }
            }
            Phase::Recording => self.finish_recording(),
            Phase::Idle | Phase::Transcribing => {}
        }
    }

    fn begin_recording(&self) {
        if !matches!(self.state.borrow().voice, Phase::Pressed { .. }) || !self.input_open() {
            return;
        }
        let model = self.cfg.borrow().voice.model;
        if !self.voice.is_ready(model) {
            self.download_voice_model(true);
            let percent = self.voice.download_percent(model).unwrap_or(0);
            return self.voice_failed(&format!("语音模型正在下载（{percent}%），完成后就可以按住说话"));
        }
        match platform::microphone() {
            Microphone::Allowed => {}
            Microphone::NotAsked => {
                platform::request_microphone();
                return self.voice_failed("请先允许使用麦克风，然后再按住快捷键说话");
            }
            Microphone::Denied => {
                return self.voice_failed(
                    "没有麦克风权限：请在 系统设置 → 隐私与安全性 → 麦克风 中允许启动本程序的应用，然后重启本程序",
                );
            }
        }
        self.record_with(Recorder::start());
    }

    fn record_with(&self, recorder: Recorder) {
        self.voice.preload(self.cfg.borrow().voice.model);
        {
            let mut s = self.state.borrow_mut();
            s.voice = Phase::Recording;
            s.voice_seq += 1;
            s.recorder = Some(recorder);
        }
        self.window.set_voice_level(0.0);
        self.window.set_voice(VoiceState::Listening);
        let started = std::time::Instant::now();
        self.level_timer.start(slint::TimerMode::Repeated, Duration::from_millis(60), move || {
            post(move |app| app.recording_tick(started))
        });
    }

    fn recording_tick(&self, started: std::time::Instant) {
        let (level, failure) = {
            let mut s = self.state.borrow_mut();
            let Some(r) = s.recorder.as_mut() else { return };
            (r.level(), r.failure())
        };
        if let Some(e) = failure {
            return self.voice_failed(&format!("录音失败：{e}"));
        }
        self.window.set_voice_level(level);
        if started.elapsed() >= Duration::from_secs(MAX_SECONDS.into()) {
            self.finish_recording();
        }
    }

    fn finish_recording(&self) {
        self.level_timer.stop();
        let (recorder, seq) = {
            let mut s = self.state.borrow_mut();
            let Some(r) = s.recorder.take() else { return };
            s.voice = Phase::Transcribing;
            (r, s.voice_seq)
        };
        self.window.set_voice(VoiceState::Transcribing);
        let cfg = self.cfg.borrow().voice.clone();
        self.voice.transcribe(recorder, cfg.model, cfg.language, move |result| {
            post(move |app| app.on_transcribed(seq, result))
        });
    }

    fn on_transcribed(&self, seq: u64, result: anyhow::Result<Option<String>>) {
        if !self.voice_is_current(seq) {
            return; // 用户已经按 Esc 取消
        }
        match result {
            Err(e) => self.voice_failed(&format!("语音识别失败：{e:#}")),
            Ok(None) => self.voice_failed("没有听清，请按住快捷键再说一次"),
            Ok(Some(text)) => {
                // 输入条里已经打了字时，把说的话接在后面
                let text = format!("{}{text}", self.window.get_query());
                self.window.set_query(text.clone().into());
                slint::Timer::single_shot(PREVIEW, move || {
                    post(move |app| {
                        if app.voice_is_current(seq) {
                            app.submit(text, "voice");
                        }
                    })
                });
            }
        }
    }

    fn voice_is_current(&self, seq: u64) -> bool {
        let s = self.state.borrow();
        s.voice == Phase::Transcribing && s.voice_seq == seq
    }

    fn voice_failed(&self, message: &str) {
        self.cancel_voice();
        self.close_input();
        self.notify(message, false);
    }

    /// 放弃当前的语音输入。返回是否真的有语音输入在进行。
    pub(super) fn cancel_voice(&self) -> bool {
        self.hold_timer.stop();
        self.level_timer.stop();
        self.window.set_voice(VoiceState::Off);
        let mut s = self.state.borrow_mut();
        s.recorder = None;
        matches!(std::mem::take(&mut s.voice), Phase::Recording | Phase::Transcribing)
    }

    /// 语音已启用但模型还没下载时，在后台下载。`quiet` 时不弹出开始下载的提示。
    pub fn download_voice_model(&self, quiet: bool) {
        let cfg = self.cfg.borrow().voice.clone();
        if !cfg.enabled || self.voice.is_ready(cfg.model) {
            return;
        }
        let started = self.voice.start_download(cfg.model, cfg.source, |result| {
            post(move |app| {
                match &result {
                    Ok(()) => {
                        app.voice.preload(app.cfg.borrow().voice.model);
                        let key = app.cfg.borrow().hotkey.toggle.clone();
                        app.notify_if_idle(&format!("语音模型已就绪，按住 {key} 就可以说话"), true);
                    }
                    Err(e) => {
                        tracing::error!("下载语音模型失败: {e:#}");
                        app.notify_if_idle("语音模型下载失败，可在 设置 → 语音 中重试或更换下载源", false);
                    }
                }
                app.refresh_voice_status(result.err().map(|e| format!("下载失败：{e:#}")));
            })
        });
        if started && !quiet {
            let mb = cfg.model.size() / 1_000_000;
            self.notify_if_idle(&format!("正在后台下载语音模型（{mb} MB），完成后可以按住快捷键说话"), true);
        }
    }

    /// 用户正在输入时不打扰
    fn notify_if_idle(&self, text: &str, ok: bool) {
        if !self.input_open() {
            self.notify(text, ok);
        }
    }

    /// 调试用：把 WAV 文件当作录音结果（环境变量 `DESK_AGENT_DEBUG_VOICE`）
    pub fn debug_voice(&self, wav: PathBuf) {
        match read_wav(&wav) {
            Ok(samples) => {
                self.open_input();
                self.record_with(Recorder::from_samples(samples));
                slint::Timer::single_shot(Duration::from_millis(1500), || post(|app| app.toggle_released()));
            }
            Err(e) => tracing::error!("{e:#}"),
        }
    }
}
