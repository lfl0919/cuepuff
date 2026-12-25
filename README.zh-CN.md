<p align="center"><img src="assets/icon.svg" width="128" alt=""></p>
<h1 align="center">CuePuff 泡芙</h1>
<p align="center">轻轻一唤，事已办成<br><a href="https://cuepuff.com">cuepuff.com</a> · <a href="README.md">English</a></p>

CuePuff 是住在你桌面上的助手。按下快捷键，说出或打出想做的事，它看懂屏幕，替你把每一步做完。没有合适的软件时，它当场画一个能用的小工具。

用 Rust 编写，界面使用 [Slint](https://slint.dev)。

<p align="center"><a href="https://cuepuff.com/#film"><img src="docs/images/demo-zh.webp" width="720" alt="观看 54 秒演示视频"></a></p>
<p align="center"><sub>54 秒演示，Mac 上的真实录屏，等待和部分步骤已剪短。</sub></p>

<p align="center">
<img src="docs/images/weather-zh.webp" width="190" alt="天气窗口">
<img src="docs/images/todo-zh.webp" width="190" alt="待办窗口">
<img src="docs/images/days-zh.webp" width="190" alt="倒数日窗口">
<img src="docs/images/bill-zh.webp" width="190" alt="账单窗口">
</p>
<p align="center"><sub>CuePuff 画出的窗口，内容为示例。</sub></p>

> [!WARNING]
> 这是早期版本。它按大模型的指令操作你的鼠标、键盘和应用，而模型会出错。使用时请留意它在做什么，重要的东西先备份。

## 能做什么

- **操作应用**：通过系统的辅助功能接口读出按钮和文字并直接按下，很多事在后台完成，不抢你的鼠标。读不到界面元素时，改用截图。
- **即时绘制**：模型编写 Slint 代码，CuePuff 当场编译成窗口或全屏特效。工具能保存数据、读取你选的文件，也能收进工具箱。
- **画出选项**：需要你拿主意时，把选项画成画面，点一下就行。
- **定时提醒**：支持一次性、每天、工作日和每周。到点时怎么提醒，由它当场决定。
- **本地语音**：按住快捷键说话，用 Whisper 在本机转成文字。
- **中途插话**：它正忙时也能补充或纠正，不用从头再来。
- **接入 MCP 服务**：本地或远程，按需连接。

## 支持的系统

| 系统 | 情况 |
|---|---|
| macOS 13 或更高版本 | 已支持，在 macOS 15.5、Apple 芯片上开发和测试 |
| Windows 10 和 11，64 位 | 从 0.1.0 开始支持。比 Mac 版新，遇到问题欢迎[反馈](https://github.com/lfl0919/cuepuff/issues) |

## 使用条件

- 一个兼容 OpenAI 接口的模型服务密钥，已预设 DeepSeek 和通义千问。能看图的模型效果最好，纯文字模型也能操作大多数应用。
- 在 macOS 上编译需要：较新的 Rust（开发时使用 1.94）、Xcode 命令行工具和 `cmake`（`brew install cmake`）。

暂不支持 Claude 原生接口。

## 安装

安装包都在 [Releases](https://github.com/lfl0919/cuepuff/releases) 页面。

**Apple 芯片的 Mac**：打开 `.dmg`，把 CuePuff 拖进“应用程序”。应用没有经过苹果公证，第一次打开会被系统拦住：到 **系统设置 → 隐私与安全性**，往下找到 **仍要打开**。每次更新后，需要重新授权系统权限。

**Windows**：解压后运行 `CuePuff.exe`。程序没有签名，可能需要点 **更多信息 → 仍要运行**。

## 编译和运行

```bash
./scripts/bundle_macos.sh
open dist/CuePuff.app
```

默认使用临时签名，每次重新打包后要重新授权系统权限。有签名证书时，传入证书名就能一直保留：

```bash
SIGN_IDENTITY="你的证书名" ./scripts/bundle_macos.sh
```

首次打开时，在设置窗口填好模型服务，再按提示允许“辅助功能”和“屏幕录制”。麦克风权限只在使用语音时需要，语音模型（约 190 MB）会在后台下载。

| Mac | Windows | 作用 |
|---|---|---|
| `⌥ Space` | `Alt + 空格` | 打开或关闭输入条，按住说话 |
| `⌘ ⇧ Esc` | `Ctrl + Alt + Shift + Esc` | 紧急停止 |

两个快捷键都能在设置里修改。

<p align="center"><img src="docs/images/settings.webp" width="720" alt="模型设置页"></p>

## 隐私与安全

- 你说的话，以及任务需要的截图和屏幕文字，会发给你设置的模型服务。CuePuff 没有自己的服务器。
- 对话、工具和它们的数据存在本机的 SQLite 数据库，API Key 存在 macOS 钥匙串或 Windows 凭据管理器。
- 删除、发送、提交、付款之前，模型被要求先征得你的同意。这是对模型的要求，不是技术上的强制拦截。
- 读过你文件的工具不能再联网，这一条由程序强制执行。
- 本地 MCP 服务会作为程序在你的电脑上运行，只添加你信任的。

## 开发

```bash
cargo test --bins
cargo clippy --all-targets
```

架构、行为约定和调试开关见 [docs/requirements.md](docs/requirements.md)。`desk-agent` 是项目的旧名，可执行文件、应用标识和数据目录仍在使用。

## 许可证

[GPL-3.0-only](LICENSE)
