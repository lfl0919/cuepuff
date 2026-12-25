#!/usr/bin/env bash
# 在 macOS 上检查 Windows UIA 代码（src/a11y/windows.rs）能否通过编译。
# 整个项目有 C 依赖，无法在 Mac 上交叉编译到 Windows；这几个文件是纯 Rust，可以单独检查。
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DIR="${TMPDIR:-/tmp}/desk-agent-uia-check"
mkdir -p "$DIR/src"
rustup target list --installed | grep -q x86_64-pc-windows-msvc || rustup target add x86_64-pc-windows-msvc
cat > "$DIR/Cargo.toml" <<TOML
[package]
name = "uia-check"
version = "0.0.0"
edition = "2024"

[dependencies]
anyhow = "1"

[target.'cfg(target_os = "windows")'.dependencies]
uiautomation = "0.25"
windows = { version = "0.62", features = ["Win32_Foundation", "Win32_System_Com", "Win32_System_Threading", "Win32_UI_Shell", "Win32_UI_WindowsAndMessaging"] }
TOML
cat > "$DIR/src/lib.rs" <<RS
#![allow(dead_code)]
pub const MAX_ELEMENTS: usize = 150;
#[path = "$ROOT/src/a11y/types.rs"]
pub mod types;
#[path = "$ROOT/src/a11y/names.rs"]
pub mod names;
#[cfg(target_os = "windows")]
#[path = "$ROOT/src/a11y/windows.rs"]
pub mod windows;
RS
cd "$DIR" && cargo check --tests --target x86_64-pc-windows-msvc
