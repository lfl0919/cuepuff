//! 展示图片和视频：在本机或网上找、读取并解码。窗口本身见 `ui/stage.rs`。

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use image::{AnimationDecoder, DynamicImage, ImageDecoder, ImageReader};
use serde::{Deserialize, Serialize};
use slint::{Rgba8Pixel, SharedPixelBuffer};

const USER_AGENT: &str = concat!("desk-agent/", env!("CARGO_PKG_VERSION"));
const MAX_BYTES: usize = 60 * 1024 * 1024;
/// 解码后最长边，够铺满常见屏幕，又不会占太多内存
const MAX_EDGE: u32 = 2560;
/// 动图最多保留的像素总数（约 200 MB）
const MAX_ANIMATION_PIXELS: u64 = 50_000_000;

const IMAGE_EXT: [&str; 11] = ["png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff", "heic", "heif", "avif"];
const VIDEO_EXT: [&str; 10] = ["mp4", "mov", "m4v", "m3u8", "mkv", "avi", "webm", "mp3", "m4a", "wav"];

/// `media` 工具的参数
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaRequest {
    /// open / find / search_web
    pub action: String,
    /// 本机路径或 http(s) 地址
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// image / video / any
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub muted: bool,
}

/// `window` 工具的参数
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowRequest {
    /// list / set / close / play / pause / mute / unmute / seek
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// 相对当前大小的倍数
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scale: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dx: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dy: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seconds: Option<f64>,
}

/// 一帧画面及停留时间；静态图片只有一帧
pub struct Frame {
    pub pixels: SharedPixelBuffer<Rgba8Pixel>,
    pub delay: Duration,
}

pub enum Media {
    Picture(Vec<Frame>),
    /// 交给系统播放器的地址（绝对路径或 URL）
    Video(String),
}

/// `~` 展开为用户目录
pub fn expand(path: &str) -> PathBuf {
    let path = path.trim().trim_start_matches("file://");
    match (path.strip_prefix('~'), directories::BaseDirs::new()) {
        (Some(rest), Some(dirs)) => dirs.home_dir().join(rest.trim_start_matches('/')),
        _ => PathBuf::from(path),
    }
}

fn is_url(source: &str) -> bool {
    source.starts_with("http://") || source.starts_with("https://")
}

fn extension(source: &str) -> String {
    let path = source.split(['?', '#']).next().unwrap_or_default();
    Path::new(path).extension().unwrap_or_default().to_string_lossy().to_lowercase()
}

/// 读取要展示的内容。图片在这里解码好，视频只确认能找到。
pub async fn load(source: &str) -> Result<Media> {
    let source = source.trim();
    let video = VIDEO_EXT.contains(&extension(source).as_str());
    let bytes = if is_url(source) {
        if video {
            return Ok(Media::Video(source.to_string()));
        }
        match download(source).await? {
            Some(bytes) => bytes,
            None => return Ok(Media::Video(source.to_string())),
        }
    } else {
        let path = expand(source);
        let meta = tokio::fs::metadata(&path).await.with_context(|| format!("打不开 {}", path.display()))?;
        if !meta.is_file() {
            bail!("{} 不是文件", path.display());
        }
        if video {
            return Ok(Media::Video(path.display().to_string()));
        }
        if meta.len() as usize > MAX_BYTES {
            bail!("图片太大（{} MB）", meta.len() / 1_000_000);
        }
        tokio::fs::read(&path).await.with_context(|| format!("读取 {} 失败", path.display()))?
    };
    tokio::task::spawn_blocking(move || decode(&bytes).map(Media::Picture)).await?
}

/// 下载图片；返回 None 表示内容是视频，应交给播放器
async fn download(url: &str) -> Result<Option<Vec<u8>>> {
    let http = reqwest::Client::builder().user_agent(USER_AGENT).timeout(Duration::from_secs(30)).build()?;
    let mut resp = http.get(url).send().await.context("下载失败")?.error_for_status()?;
    let kind = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
    if kind.starts_with("video/") {
        return Ok(None);
    }
    if kind.starts_with("text/html") {
        bail!("这个地址是网页，不是图片。需要图片文件本身的地址");
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        bytes.extend_from_slice(&chunk);
        if bytes.len() > MAX_BYTES {
            bail!("图片太大");
        }
    }
    Ok(Some(bytes))
}

pub fn decode(bytes: &[u8]) -> Result<Vec<Frame>> {
    let reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    if reader.format() == Some(image::ImageFormat::Gif)
        && let Ok(frames) = decode_gif(bytes)
        && frames.len() > 1
    {
        return Ok(frames);
    }
    let decoded = reader.into_decoder().and_then(|mut d| {
        // 手机照片靠方向标记来摆正
        let orientation = d.orientation()?;
        let mut img = DynamicImage::from_decoder(d)?;
        img.apply_orientation(orientation);
        Ok(img)
    });
    let img = match decoded {
        Ok(img) => img,
        // HEIC 等格式交给系统解码
        Err(e) => crate::platform::decode_image(bytes)
            .and_then(|(w, h, rgba)| image::RgbaImage::from_raw(w, h, rgba))
            .map(DynamicImage::ImageRgba8)
            .ok_or_else(|| anyhow!("不是能识别的图片：{e}"))?,
    };
    Ok(vec![Frame { pixels: to_pixels(img), delay: Duration::ZERO }])
}

fn decode_gif(bytes: &[u8]) -> Result<Vec<Frame>> {
    let decoder = image::codecs::gif::GifDecoder::new(Cursor::new(bytes))?;
    let mut frames = Vec::new();
    let mut total = 0;
    for frame in decoder.into_frames() {
        let frame = frame?;
        let delay = Duration::from(frame.delay()).max(Duration::from_millis(20));
        let pixels = to_pixels(DynamicImage::ImageRgba8(frame.into_buffer()));
        total += u64::from(pixels.width()) * u64::from(pixels.height());
        frames.push(Frame { pixels, delay });
        if total > MAX_ANIMATION_PIXELS {
            break;
        }
    }
    Ok(frames)
}

fn to_pixels(img: DynamicImage) -> SharedPixelBuffer<Rgba8Pixel> {
    let img = if img.width().max(img.height()) > MAX_EDGE {
        img.resize(MAX_EDGE, MAX_EDGE, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let rgba = img.into_rgba8();
    SharedPixelBuffer::clone_from_slice(rgba.as_raw(), rgba.width(), rgba.height())
}

/// 按文件名在常用文件夹里找，最近修改的排前面
pub fn find(query: &str, kind: &str, folder: Option<&str>) -> Result<String> {
    let roots: Vec<PathBuf> = match folder.map(str::trim).filter(|f| !f.is_empty()) {
        Some(f) => vec![expand(f)],
        None => {
            let dirs = directories::UserDirs::new().context("找不到用户目录")?;
            [dirs.desktop_dir(), dirs.download_dir(), dirs.picture_dir(), dirs.video_dir(), dirs.document_dir()]
                .into_iter()
                .flatten()
                .map(Path::to_path_buf)
                .collect()
        }
    };
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut found = Vec::new();
    let mut unreadable = Vec::new();
    let mut walk = Walk { deadline: Instant::now() + Duration::from_secs(4), words, kind: kind.to_string() };
    for root in &roots {
        if std::fs::read_dir(root).is_err() {
            unreadable.push(root.display().to_string());
        }
        walk.visit(root, 0, &mut found);
    }
    found.sort_by_key(|(time, ..)| std::cmp::Reverse(*time));
    let total = found.len();
    let mut out = if total == 0 {
        "没有找到。可以换个更短的关键词，或者用 folder 指定文件夹".to_string()
    } else {
        found
            .iter()
            .take(12)
            .map(|(time, size, path)| {
                let time = chrono::DateTime::<chrono::Local>::from(*time).format("%Y-%m-%d %H:%M");
                format!("{}（{time}，{} KB）", path.display(), size / 1024)
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    if total > 12 {
        out.push_str(&format!("\n……共 {total} 个，只列出最近的 12 个"));
    }
    if !unreadable.is_empty() {
        out.push_str(&format!("\n读不了这些文件夹（可能没有权限）：{}", unreadable.join("、")));
    }
    Ok(out)
}

struct Walk {
    deadline: Instant,
    words: Vec<String>,
    kind: String,
}

impl Walk {
    fn visit(&mut self, dir: &Path, depth: u32, found: &mut Vec<(SystemTime, u64, PathBuf)>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            if Instant::now() > self.deadline || found.len() >= 5000 {
                return;
            }
            let name = entry.file_name().to_string_lossy().to_lowercase();
            let Ok(meta) = entry.metadata() else { continue };
            if name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            let ext = path.extension().unwrap_or_default().to_string_lossy().to_lowercase();
            if meta.is_dir() {
                // 带扩展名的多半是应用、照片图库这类「包」，不进去翻
                if depth < 5 && ext.is_empty() && name != "node_modules" && name != "target" {
                    self.visit(&path, depth + 1, found);
                }
                continue;
            }
            let wanted = match self.kind.as_str() {
                "image" => IMAGE_EXT.contains(&ext.as_str()),
                "video" => VIDEO_EXT.contains(&ext.as_str()),
                _ => true,
            };
            if wanted && self.words.iter().all(|w| name.contains(w.as_str())) {
                found.push((meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), meta.len(), path));
            }
        }
    }
}

/// 在维基共享资源上搜图片（免费、不需要密钥）
pub async fn search_web(query: &str) -> Result<String> {
    if query.trim().is_empty() {
        bail!("缺少 query");
    }
    let http = reqwest::Client::builder().user_agent(USER_AGENT).timeout(Duration::from_secs(20)).build()?;
    let url = reqwest::Url::parse_with_params(
        "https://commons.wikimedia.org/w/api.php",
        &[
            ("action", "query"), ("format", "json"), ("generator", "search"), ("gsrnamespace", "6"), ("gsrlimit", "8"),
            ("gsrsearch", &format!("filetype:bitmap {}", query.trim())), ("prop", "imageinfo"),
            ("iiprop", "url|size"), ("iiurlwidth", "1280"),
        ],
    )?;
    let body: serde_json::Value = http.get(url).send().await.context("搜索失败")?.error_for_status()?.json().await?;
    let mut pages: Vec<_> = body["query"]["pages"].as_object().map(|p| p.values().collect()).unwrap_or_default();
    pages.sort_by_key(|p| p["index"].as_i64().unwrap_or(i64::MAX));
    let lines: Vec<String> = pages
        .iter()
        .filter_map(|p| {
            let info = &p["imageinfo"][0];
            let link = info["thumburl"].as_str()?.split('?').next()?;
            let title = p["title"].as_str().unwrap_or_default().trim_start_matches("File:");
            Some(format!("{title}（{}×{}）\n  {link}", info["width"], info["height"]))
        })
        .collect();
    if lines.is_empty() {
        return Ok("没有搜到。换成英文关键词通常更容易找到".into());
    }
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut out = Vec::new();
        let img = image::RgbaImage::from_fn(w, h, |x, _| image::Rgba([(x % 256) as u8, 120, 40, 255]));
        DynamicImage::ImageRgba8(img).write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png).unwrap();
        out
    }

    #[test]
    fn decodes_and_limits_size() {
        let f = decode(&png(300, 200)).unwrap();
        assert_eq!((f.len(), f[0].pixels.width(), f[0].pixels.height()), (1, 300, 200));
        let f = decode(&png(5000, 1000)).unwrap();
        assert_eq!((f[0].pixels.width(), f[0].pixels.height()), (2560, 512));
        assert!(decode(b"<html>not an image</html>").is_err());
    }

    #[test]
    fn decodes_animation() {
        let mut out = Vec::new();
        {
            let mut enc = image::codecs::gif::GifEncoder::new(&mut out);
            for c in [0u8, 255] {
                let img = image::RgbaImage::from_pixel(8, 8, image::Rgba([c, 0, 0, 255]));
                let delay = image::Delay::from_numer_denom_ms(120, 1);
                enc.encode_frame(image::Frame::from_parts(img, 0, 0, delay)).unwrap();
            }
        }
        let f = decode(&out).unwrap();
        assert_eq!((f.len(), f[0].delay), (2, Duration::from_millis(120)));
    }

    #[tokio::test]
    async fn finds_and_loads_local_files() {
        let dir = std::env::temp_dir().join(format!("desk-agent-media-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("子目录/包.app")).unwrap();
        std::fs::write(dir.join("旧 Cat.png"), png(4, 4)).unwrap();
        std::fs::write(dir.join("子目录/cat 新.PNG"), png(4, 4)).unwrap();
        std::fs::write(dir.join("子目录/包.app/cat.png"), png(4, 4)).unwrap();
        std::fs::write(dir.join("cat.mp4"), b"x").unwrap();
        let old = std::fs::File::options().write(true).open(dir.join("旧 Cat.png")).unwrap();
        old.set_modified(SystemTime::now() - Duration::from_secs(3600)).unwrap();

        let folder = dir.to_str().unwrap();
        let list = find("cat", "image", Some(folder)).unwrap();
        let lines: Vec<&str> = list.lines().collect();
        assert_eq!(lines.len(), 2, "{list}");
        assert!(lines[0].contains("新.PNG") && lines[1].contains("旧"), "{list}");
        assert!(find("", "video", Some(folder)).unwrap().contains("cat.mp4"));

        assert!(matches!(load(dir.join("旧 Cat.png").to_str().unwrap()).await.unwrap(), Media::Picture(_)));
        assert!(matches!(load(dir.join("cat.mp4").to_str().unwrap()).await.unwrap(), Media::Video(_)));
        assert!(load("/不存在.png").await.is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}
