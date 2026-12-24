//! 麦克风录音：在独立线程里打开设备（打开设备可能耗时，不能卡住界面），松开后得到 16kHz 单声道音频。

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample};
use tokio::sync::oneshot;

pub const SAMPLE_RATE: u32 = 16_000;
/// 单次录音上限，超过后不再继续保存
pub const MAX_SECONDS: u32 = 60;
/// 松开后再录一小会儿，避免最后一个字被截掉
const TAIL: Duration = Duration::from_millis(200);

pub struct Recorder {
    level: Arc<AtomicU32>,
    stop: mpsc::Sender<()>,
    result: oneshot::Receiver<Result<Vec<f32>>>,
}

impl Recorder {
    pub fn start() -> Self {
        let level = Arc::new(AtomicU32::new(0));
        let (stop, stop_rx) = mpsc::channel();
        let (result_tx, result) = oneshot::channel();
        let shared = level.clone();
        std::thread::spawn(move || {
            let _ = result_tx.send(record(&shared, &stop_rx));
        });
        Self { level, stop, result }
    }

    /// 调试用：不使用麦克风，直接以给定音频作为录音结果
    pub fn from_samples(samples: Vec<f32>) -> Self {
        let (stop, _) = mpsc::channel();
        let (tx, result) = oneshot::channel();
        let _ = tx.send(Ok(samples));
        Self { level: Arc::new(AtomicU32::new(0.6f32.to_bits())), stop, result }
    }

    /// 当前音量，0～1，用于说话时的动画
    pub fn level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }

    /// 录音还没停止就已经结束，说明打开设备失败；返回原因
    pub fn failure(&mut self) -> Option<String> {
        match self.result.try_recv() {
            Ok(Err(e)) => Some(format!("{e:#}")),
            Ok(Ok(samples)) => {
                // 只有调试音频会提前就绪：放回去等 finish 取
                *self = Self::from_samples(samples);
                None
            }
            Err(oneshot::error::TryRecvError::Empty) => None,
            Err(oneshot::error::TryRecvError::Closed) => Some("录音线程异常退出".into()),
        }
    }

    /// 停止录音并取得 16kHz 单声道音频。直接丢弃 `Recorder` 则放弃这次录音。
    pub async fn finish(self) -> Result<Vec<f32>> {
        let _ = self.stop.send(());
        self.result.await.map_err(|_| anyhow!("录音线程异常退出"))?
    }
}

fn record(level: &Arc<AtomicU32>, stop: &mpsc::Receiver<()>) -> Result<Vec<f32>> {
    let device = cpal::default_host().default_input_device().context("没有找到麦克风")?;
    let supported = device.default_input_config().context("读取麦克风参数失败")?;
    let config = supported.config();
    let rate = config.sample_rate;
    let buffer = Arc::new(Mutex::new(Vec::<f32>::new()));

    let stream = match supported.sample_format() {
        SampleFormat::F32 => open::<f32>(&device, config, &buffer, level),
        SampleFormat::I16 => open::<i16>(&device, config, &buffer, level),
        SampleFormat::I32 => open::<i32>(&device, config, &buffer, level),
        SampleFormat::U16 => open::<u16>(&device, config, &buffer, level),
        other => bail!("不支持的麦克风采样格式 {other}"),
    }
    .context("打开麦克风失败")?;
    stream.play().context("启动录音失败")?;

    // 发送端被丢弃表示取消，不需要再录尾音
    if stop.recv().is_ok() {
        std::thread::sleep(TAIL);
    }
    drop(stream);
    let samples = std::mem::take(&mut *buffer.lock().unwrap());
    Ok(resample(&samples, rate, SAMPLE_RATE))
}

fn open<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    buffer: &Arc<Mutex<Vec<f32>>>,
    level: &Arc<AtomicU32>,
) -> Result<cpal::Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = usize::from(config.channels).max(1);
    let limit = (config.sample_rate * MAX_SECONDS) as usize;
    let (buffer, level) = (buffer.clone(), level.clone());
    let stream = device.build_input_stream(
        config,
        move |data: &[T], _: &cpal::InputCallbackInfo| {
            let mut buffer = buffer.lock().unwrap();
            let mut energy = 0.0f32;
            for frame in data.chunks(channels) {
                let mono = frame.iter().map(|s| f32::from_sample(*s)).sum::<f32>() / channels as f32;
                energy += mono * mono;
                if buffer.len() < limit {
                    buffer.push(mono);
                }
            }
            let rms = (energy / (data.len() / channels).max(1) as f32).sqrt();
            level.store(loudness(rms).to_bits(), Ordering::Relaxed);
        },
        |e| tracing::warn!("录音出错: {e}"),
        None,
    )?;
    Ok(stream)
}

/// 均方根音量 → 0～1（-55dB 到 -15dB 线性映射，接近人耳感受）
fn loudness(rms: f32) -> f32 {
    ((20.0 * rms.max(1e-6).log10() + 55.0) / 40.0).clamp(0.0, 1.0)
}

/// 整段音频里最响的 100ms 的均方根音量，用来判断有没有人说话
pub fn peak_rms(samples: &[f32]) -> f32 {
    samples
        .chunks((SAMPLE_RATE / 10) as usize)
        .map(|c| (c.iter().map(|s| s * s).sum::<f32>() / c.len() as f32).sqrt())
        .fold(0.0, f32::max)
}

/// 加窗 sinc 重采样。降采样时同时低通滤波，避免高频混叠成噪声。
fn resample(input: &[f32], from: u32, to: u32) -> Vec<f32> {
    if from == to || input.is_empty() {
        return input.to_vec();
    }
    const ZERO_CROSSINGS: f64 = 12.0;
    const TABLE_PER_CROSSING: usize = 256;
    // 查表代替逐点计算 sin / cos
    let table: Vec<f32> = (0..=(ZERO_CROSSINGS as usize * TABLE_PER_CROSSING + 1))
        .map(|i| {
            let x = i as f64 / TABLE_PER_CROSSING as f64;
            if x >= ZERO_CROSSINGS {
                return 0.0;
            }
            let sinc = if i == 0 { 1.0 } else { (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x) };
            let window = 0.5 + 0.5 * (std::f64::consts::PI * x / ZERO_CROSSINGS).cos();
            (sinc * window) as f32
        })
        .collect();

    let step = f64::from(from) / f64::from(to);
    let cutoff = (1.0 / step).min(1.0);
    let half = ZERO_CROSSINGS / cutoff;
    let count = (input.len() as f64 / step) as usize;
    (0..count)
        .map(|i| {
            let center = i as f64 * step;
            let start = (center - half).ceil().max(0.0) as usize;
            let end = ((center + half).floor() as usize).min(input.len() - 1);
            let sum: f32 = (start..=end)
                .map(|j| {
                    let x = (j as f64 - center).abs() * cutoff;
                    input[j] * table[((x * TABLE_PER_CROSSING as f64).round() as usize).min(table.len() - 1)]
                })
                .sum();
            sum * cutoff as f32
        })
        .collect()
}

/// 读取 16 位 PCM 的 WAV 文件（调试和测试用）
pub fn read_wav(path: &std::path::Path) -> Result<Vec<f32>> {
    let bytes = std::fs::read(path).with_context(|| format!("读取失败: {}", path.display()))?;
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        bail!("不是 WAV 文件");
    }
    let (mut channels, mut rate) = (1usize, SAMPLE_RATE);
    let mut pos = 12;
    while pos + 8 <= bytes.len() {
        let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into()?) as usize;
        let body = &bytes[pos + 8..(pos + 8 + size).min(bytes.len())];
        match &bytes[pos..pos + 4] {
            b"fmt " if body.len() >= 16 => {
                channels = usize::from(u16::from_le_bytes([body[2], body[3]])).max(1);
                rate = u32::from_le_bytes(body[4..8].try_into()?);
                if u16::from_le_bytes([body[14], body[15]]) != 16 {
                    bail!("只支持 16 位 PCM");
                }
            }
            b"data" => {
                let mono: Vec<f32> = body
                    .chunks_exact(2 * channels)
                    .map(|f| {
                        f.chunks_exact(2).map(|s| f32::from(i16::from_le_bytes([s[0], s[1]])) / 32768.0).sum::<f32>()
                            / channels as f32
                    })
                    .collect();
                return Ok(resample(&mono, rate, SAMPLE_RATE));
            }
            _ => {}
        }
        pos += 8 + size + size % 2;
    }
    bail!("WAV 文件里没有音频数据")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f32, rate: u32) -> Vec<f32> {
        (0..rate).map(|i| (std::f32::consts::TAU * freq * i as f32 / rate as f32).sin()).collect()
    }

    fn rms(s: &[f32]) -> f32 {
        (s.iter().map(|v| v * v).sum::<f32>() / s.len() as f32).sqrt()
    }

    #[test]
    fn resample_keeps_speech_and_removes_aliasing() {
        for rate in [48_000, 44_100, 8_000] {
            let out = resample(&sine(1000.0, rate), rate, SAMPLE_RATE);
            assert!((out.len() as i64 - 16_000).abs() <= 1, "{rate}: {}", out.len());
            // 与直接生成的 16kHz 正弦波逐点比较（去掉两端）
            let expected = sine(1000.0, SAMPLE_RATE);
            let diff: Vec<f32> = (200..15_000).map(|i| out[i] - expected[i]).collect();
            assert!(rms(&diff) < 0.02, "{rate}: 误差 {}", rms(&diff));
        }
        // 12kHz 超出 16kHz 采样能表示的范围，应被滤掉而不是混叠成 4kHz
        let out = resample(&sine(12_000.0, 48_000), 48_000, SAMPLE_RATE);
        assert!(rms(&out[200..15_000]) < 0.01);
    }

    #[test]
    fn loudness_range() {
        assert_eq!(loudness(0.0), 0.0);
        assert!(loudness(0.03) > 0.4 && loudness(0.03) < 0.8);
        assert_eq!(loudness(1.0), 1.0);
        assert_eq!(peak_rms(&vec![0.0; 16_000]), 0.0);
        assert!(peak_rms(&sine(440.0, SAMPLE_RATE)) > 0.7);
    }
}
