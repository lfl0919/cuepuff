//! 工具读写用户的文件：每次都弹出系统的选择框，只能碰用户亲手选的那一个。

use std::path::{Path, PathBuf};

const MAX_TEXT_BYTES: u64 = 5 * 1024 * 1024;

pub enum Picked {
    Text(String),
    TooLarge,
    /// 图片等二进制文件：没有文字内容，但路径可以交给 Picture 显示
    Binary,
    Failed(String),
}

/// `kinds` 为逗号分隔的扩展名，空表示任意文件
pub async fn pick(kinds: &str) -> Option<PathBuf> {
    let ext: Vec<&str> = kinds.split([',', ' ']).map(|k| k.trim().trim_start_matches('.')).filter(|k| !k.is_empty()).collect();
    let mut dialog = rfd::AsyncFileDialog::new().set_title("选择文件");
    if !ext.is_empty() {
        dialog = dialog.add_filter("文件", &ext);
    }
    dialog.pick_file().await.map(|f| f.path().to_path_buf())
}

pub async fn pick_save(name: &str) -> Option<PathBuf> {
    // 建议的文件名里不允许带路径
    let name = Path::new(name).file_name().map_or("未命名.txt".into(), |n| n.to_string_lossy().into_owned());
    rfd::AsyncFileDialog::new().set_title("保存到").set_file_name(name).save_file().await.map(|f| f.path().to_path_buf())
}

pub fn read(path: &Path) -> Picked {
    match std::fs::metadata(path) {
        Ok(m) if m.len() > MAX_TEXT_BYTES => return Picked::TooLarge,
        Err(e) => return Picked::Failed(e.to_string()),
        _ => {}
    }
    match std::fs::read(path) {
        Ok(bytes) => decode(&bytes).map_or(Picked::Binary, Picked::Text),
        Err(e) => Picked::Failed(e.to_string()),
    }
}

/// UTF-8（可带 BOM）、UTF-16，以及中文 Windows 软件常导出的 GBK
fn decode(bytes: &[u8]) -> Option<String> {
    if let Some((encoding, _)) = encoding_rs::Encoding::for_bom(bytes) {
        let (text, _, bad) = encoding.decode(bytes);
        return (!bad).then(|| text.into_owned());
    }
    if bytes.contains(&0) {
        return None;
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return Some(text.to_string());
    }
    let (text, _, bad) = encoding_rs::GB18030.decode(bytes);
    (!bad).then(|| text.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_common_text_files() {
        assert_eq!(decode("日期,金额".as_bytes()).as_deref(), Some("日期,金额"));
        assert_eq!(decode(b"\xef\xbb\xbfa,b").as_deref(), Some("a,b"));
        assert_eq!(decode(&encoding_rs::GB18030.encode("日期,金额").0).as_deref(), Some("日期,金额"));
        assert_eq!(decode(b"\x89PNG\r\n\x1a\n\0\0\0"), None);
        assert_eq!(decode(b"").as_deref(), Some(""));
    }
}
