//! 其他平台暂不支持读取界面元素。

use anyhow::{Result, bail};

use super::types::*;

pub struct Handle;

pub fn list_apps() -> Result<Vec<AppInfo>> {
    bail!("当前平台不支持读取界面元素")
}

pub fn frontmost_app() -> Option<String> {
    None
}

pub fn activate(_app: &str) -> Result<Option<String>> {
    bail!("当前平台不支持切换应用")
}

pub fn open(_app: &str) -> Result<Opened> {
    bail!("当前平台不支持打开应用")
}

pub fn snapshot(_app: Option<&str>, _menu: Option<&str>) -> Result<(Snapshot, Vec<Handle>)> {
    bail!("当前平台不支持读取界面元素")
}

pub fn perform(_handle: &Handle, _element: &Element, _action: &Action) -> Result<String> {
    bail!("当前平台不支持操作界面元素")
}
