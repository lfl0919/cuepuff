//! 语音模型（whisper.cpp 的 ggml 文件）的下载：断点续传、备用源、大小与 SHA-256 校验。

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

/// 固定到某个版本，保证内容与下面的校验值一致
const REVISION: &str = "5359861c739e955e79d9a303bcbc70fb988958b1";
pub const DEFAULT_SOURCE: &str = "https://huggingface.co";
/// 首选源失败时依次尝试（内容有 SHA-256 校验，换源不影响安全）
const FALLBACK_SOURCES: [&str; 2] = [DEFAULT_SOURCE, "https://hf-mirror.com"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VoiceModel {
    #[serde(rename = "small")]
    Small,
    #[serde(rename = "large-v3-turbo")]
    LargeV3Turbo,
}

impl VoiceModel {
    pub const ALL: [Self; 2] = [Self::Small, Self::LargeV3Turbo];

    fn file_name(self) -> &'static str {
        match self {
            Self::Small => "ggml-small-q5_1.bin",
            Self::LargeV3Turbo => "ggml-large-v3-turbo-q5_0.bin",
        }
    }

    pub fn size(self) -> u64 {
        match self {
            Self::Small => 190_085_487,
            Self::LargeV3Turbo => 574_041_195,
        }
    }

    fn sha256(self) -> &'static str {
        match self {
            Self::Small => "ae85e4a935d7a567bd102fe55afc16bb595bdb618e11b2fc7591bc08120411bb",
            Self::LargeV3Turbo => "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2",
        }
    }

    pub fn path(self, dir: &Path) -> PathBuf {
        dir.join(self.file_name())
    }

    /// 文件只有在校验通过后才会改成正式文件名，所以存在且大小正确就可以用
    pub fn is_ready(self, dir: &Path) -> bool {
        std::fs::metadata(self.path(dir)).is_ok_and(|m| m.len() == self.size())
    }
}

/// 下载并校验模型。`progress` 会收到已下载的字节数。中断后再次调用会从断点继续。
pub async fn download(model: VoiceModel, dir: &Path, source: &str, progress: impl Fn(u64)) -> Result<()> {
    tokio::fs::create_dir_all(dir).await.with_context(|| format!("创建目录失败: {}", dir.display()))?;
    let preferred = source.trim().trim_end_matches('/');
    let mut sources = vec![preferred];
    sources.extend(FALLBACK_SOURCES.iter().filter(|s| **s != preferred));

    let mut errors = Vec::new();
    for source in sources.into_iter().filter(|s| !s.is_empty()) {
        match download_from(model, dir, source, &progress).await {
            Ok(()) => return Ok(()),
            Err(e) => {
                tracing::warn!("从 {source} 下载语音模型失败: {e:#}");
                errors.push(format!("{source}：{e:#}"));
            }
        }
    }
    bail!("{}", errors.join("；"))
}

async fn download_from(model: VoiceModel, dir: &Path, source: &str, progress: &impl Fn(u64)) -> Result<()> {
    let part = dir.join(format!("{}.part", model.file_name()));
    let mut done = tokio::fs::metadata(&part).await.map_or(0, |m| m.len());
    if done > model.size() {
        done = 0;
    }
    if done < model.size() {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(30))
            .build()?;
        let url = format!("{source}/ggerganov/whisper.cpp/resolve/{REVISION}/{}", model.file_name());
        let mut request = http.get(&url);
        if done > 0 {
            request = request.header("Range", format!("bytes={done}-"));
        }
        let mut response = request.send().await?.error_for_status()?;
        // 服务器不支持续传时会返回整个文件
        if response.status() != reqwest::StatusCode::PARTIAL_CONTENT {
            done = 0;
        }
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(done > 0)
            .truncate(done == 0)
            .open(&part)
            .await
            .with_context(|| format!("写入失败: {}", part.display()))?;
        progress(done);
        while let Some(chunk) = response.chunk().await? {
            done += chunk.len() as u64;
            if done > model.size() {
                break;
            }
            file.write_all(&chunk).await.context("写入模型文件失败")?;
            progress(done);
        }
        file.flush().await?;
    }

    if done != model.size() {
        // 少了可以下次续传；多了说明拿到的不是这个文件
        if done > model.size() {
            tokio::fs::remove_file(&part).await.ok();
        }
        bail!("文件不完整（{done} / {} 字节）", model.size());
    }
    let to_check = part.clone();
    let digest = tokio::task::spawn_blocking(move || sha256_file(&to_check)).await??;
    if digest != model.sha256() {
        tokio::fs::remove_file(&part).await.ok();
        bail!("文件校验失败，已丢弃");
    }
    tokio::fs::rename(&part, model.path(dir)).await.context("保存模型文件失败")?;
    Ok(())
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut hasher = Sha256::new();
    std::io::copy(&mut std::fs::File::open(path)?, &mut hasher)?;
    Ok(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}
