//! 配置读写。配置文件位于系统配置目录下的 `config.toml`，首次启动自动生成默认配置。

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

use crate::voice::{DEFAULT_SOURCE, VoiceModel};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct Config {
    pub hotkey: HotkeyConfig,
    pub llm: LlmConfig,
    pub agent: AgentConfig,
    pub voice: VoiceConfig,
}


#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeyConfig {
    /// 唤起 / 关闭输入条
    pub toggle: String,
    /// 紧急停止
    pub stop: String,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            toggle: "Alt+Space".into(),
            // TODO(需求 §12)：Windows 上的紧急停止键待定，Ctrl+Shift+Esc 与任务管理器冲突。
            stop: if cfg!(target_os = "macos") {
                "Cmd+Shift+Escape".into()
            } else {
                "Ctrl+Alt+Shift+Escape".into()
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    /// 本地模拟，不调用任何模型，用于跑通界面与流程
    Mock,
    /// Anthropic Messages API（Claude）
    Anthropic,
    /// OpenAI 兼容 /v1/chat/completions（通义 Qwen-VL 等）
    Openai,
}

/// 模型输出坐标的格式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CoordMode {
    /// 相对于发给模型的截图的像素坐标
    Pixel,
    /// 0–1000 归一化坐标
    Norm1000,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LlmConfig {
    pub provider: ProviderKind,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub coord_mode: CoordMode,
    /// 模型能否看图。不能看图时不提供电脑操作，只能绘制界面和回答问题
    pub vision: bool,
    /// 推理强度（如 DeepSeek 的 low / high / max），留空则不发送
    pub reasoning_effort: String,
    /// 模型上下文窗口（token）
    pub context_window: u64,
    pub max_output_tokens: u32,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            // 没填地址和 Key 时算没配好，启动后会自动打开设置窗口
            provider: ProviderKind::Openai,
            base_url: String::new(),
            api_key: String::new(),
            model: String::new(),
            coord_mode: CoordMode::Pixel,
            vision: true,
            reasoning_effort: String::new(),
            context_window: 1_000_000,
            max_output_tokens: 16_000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    /// 单个任务最大步数
    pub max_steps: u32,
    /// 上下文用到窗口的这个比例时触发压缩
    pub compact_ratio: f64,
    /// 判断是否需要压缩时，为一个新任务预留的 token
    pub task_reserve_tokens: u64,
    /// 截图缩放后的最长边（像素）
    pub screenshot_max_edge: u32,
    /// 每个动作执行后等待界面稳定的时间（毫秒）
    pub settle_ms: u64,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_steps: 30,
            compact_ratio: 0.8,
            task_reserve_tokens: 60_000,
            screenshot_max_edge: 1280,
            settle_ms: 600,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceConfig {
    /// 按住唤起快捷键说话
    pub enabled: bool,
    pub model: VoiceModel,
    /// 说话的语言（Whisper 语言代码），`auto` 为自动识别
    pub language: String,
    /// 模型下载源，可换成镜像站
    pub source: String,
    /// 语音模型闲置多少分钟后从内存中释放，0 表示一直保留
    pub idle_minutes: u32,
}

impl VoiceConfig {
    /// 闲置多久后释放模型；None 表示一直保留。关闭语音输入时立即释放。
    pub fn idle_limit(&self) -> Option<Duration> {
        match (self.enabled, self.idle_minutes) {
            (false, _) => Some(Duration::ZERO),
            (true, 0) => None,
            (true, m) => Some(Duration::from_secs(u64::from(m) * 60)),
        }
    }
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self { enabled: true, model: VoiceModel::Small, language: "zh".into(), source: DEFAULT_SOURCE.into(), idle_minutes: 5 }
    }
}

/// 程序用到的各个路径
#[derive(Debug, Clone)]
pub struct Paths {
    pub config_file: PathBuf,
    /// 用户的个人手册，追加到系统提示末尾
    pub playbook_file: PathBuf,
    pub data_dir: PathBuf,
    pub db_file: PathBuf,
    /// 运行期间锁住，防止重复启动
    pub lock_file: PathBuf,
    pub screenshots_dir: PathBuf,
    /// 语音模型
    pub models_dir: PathBuf,
}

impl Paths {
    /// 默认使用系统的应用数据目录；设置环境变量 `DESK_AGENT_HOME` 时，配置和数据都放到该目录
    /// （开发调试用，避免动到正在使用的数据）。
    pub fn resolve() -> Result<Self> {
        let (config_dir, data_dir) = match std::env::var_os("DESK_AGENT_HOME") {
            Some(home) => (PathBuf::from(&home), PathBuf::from(home)),
            None => {
                let dirs = ProjectDirs::from("com", "desk-agent", "desk-agent").context("无法确定用户目录")?;
                (dirs.config_dir().to_path_buf(), dirs.data_dir().to_path_buf())
            }
        };
        Ok(Self {
            config_file: config_dir.join("config.toml"),
            playbook_file: config_dir.join("playbook.md"),
            db_file: data_dir.join("desk-agent.sqlite3"),
            lock_file: data_dir.join("desk-agent.lock"),
            screenshots_dir: data_dir.join("screenshots"),
            models_dir: data_dir.join("models"),
            data_dir,
        })
    }

    /// 占用本数据目录；已有另一个程序在用时返回 None。返回的文件要一直持有到退出。
    ///
    /// 用系统文件锁而不是「文件是否存在」：程序崩溃或被强制结束时系统会自动释放，不会留下死锁。
    pub fn lock(&self) -> Result<Option<std::fs::File>> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&self.lock_file)
            .with_context(|| format!("打开锁文件失败: {}", self.lock_file.display()))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => Err(e).context("锁定数据目录失败"),
        }
    }

    pub fn ensure(&self) -> Result<()> {
        for dir in [
            self.config_file.parent().unwrap_or(Path::new(".")),
            &self.data_dir,
            &self.screenshots_dir,
        ] {
            std::fs::create_dir_all(dir).with_context(|| format!("创建目录失败: {}", dir.display()))?;
        }
        Ok(())
    }
}

impl Config {
    /// 测试用：不调用任何模型
    #[cfg(test)]
    pub fn mock() -> Self {
        Self { llm: LlmConfig { provider: ProviderKind::Mock, ..Default::default() }, ..Default::default() }
    }

    /// 检查数值范围和快捷键格式（设置窗口和 Agent 修改设置时共用）
    pub fn validate(&self) -> Result<(), String> {
        fn in_range(v: u64, lo: u64, hi: u64, name: &str) -> Result<(), String> {
            if (lo..=hi).contains(&v) { Ok(()) } else { Err(format!("「{name}」应在 {lo}～{hi} 之间")) }
        }
        in_range(self.llm.context_window, 8_000, 10_000_000, "上下文窗口")?;
        in_range(self.llm.max_output_tokens.into(), 256, 1_000_000, "单次最大输出")?;
        in_range(self.agent.max_steps.into(), 1, 200, "单个任务最多步数")?;
        in_range((self.agent.compact_ratio * 100.0).round() as u64, 10, 95, "自动压缩比例（%）")?;
        in_range(self.agent.screenshot_max_edge.into(), 640, 3840, "截图最长边")?;
        in_range(self.agent.settle_ms, 0, 5000, "动作后等待（毫秒）")?;
        in_range(self.voice.idle_minutes.into(), 0, 1440, "语音模型闲置释放（分钟）")?;
        if !["https://", "http://"].iter().any(|p| self.voice.source.starts_with(p)) {
            return Err("「下载源」需要以 https:// 开头".into());
        }
        crate::hotkey::parse(&self.hotkey).map_err(|e| format!("{e:#}"))?;
        Ok(())
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        // Key 存进钥匙串成功后，文件里就不写明文
        let mut on_disk = self.clone();
        if crate::secret::save(&self.llm.api_key) {
            on_disk.llm.api_key = String::new();
        }
        std::fs::write(path, toml::to_string_pretty(&on_disk)?)
            .with_context(|| format!("写入配置失败: {}", path.display()))
    }

    /// 读取配置；文件不存在时写入默认配置。
    pub fn load_or_init(path: &Path) -> Result<Self> {
        if !path.exists() {
            let cfg = Config::default();
            std::fs::write(path, toml::to_string_pretty(&cfg)?)
                .with_context(|| format!("写入默认配置失败: {}", path.display()))?;
            tracing::info!("已生成默认配置: {}", path.display());
            return Ok(cfg);
        }
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("读取配置失败: {}", path.display()))?;
        let mut cfg: Self = toml::from_str(&text).with_context(|| format!("配置格式错误: {}", path.display()))?;
        if cfg.llm.api_key.is_empty() {
            cfg.llm.api_key = crate::secret::load().unwrap_or_default();
        } else if crate::secret::enabled() {
            // 旧版本留下的明文，或用户手动写进文件的：挪进钥匙串
            crate::secret::load();
            if crate::secret::save(&cfg.llm.api_key) {
                cfg.save(path)?;
                tracing::info!("API Key 已移到系统钥匙串，配置文件里不再保留");
            }
        }
        Ok(cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 新用户的默认配置必须算「没配好」，否则启动后不会打开设置窗口
    #[test]
    fn default_config_asks_for_setup() {
        assert!(crate::llm::build(&Config::default().llm).is_err());
    }
}
