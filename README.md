<p align="center"><img src="assets/icon.svg" width="128" alt=""></p>
<h1 align="center">CuePuff</h1>
<p align="center">Just say the word.<br><a href="https://cuepuff.com/en/">cuepuff.com</a> · <a href="README.zh-CN.md">简体中文</a></p>

CuePuff is an assistant that lives on your desktop. Press a shortcut, say or type what you want done, and it reads the screen and carries out the steps. If no app fits the job, it draws a small working one on the spot.

It is written in Rust, with [Slint](https://slint.dev) for the interface.

<p align="center"><a href="https://cuepuff.com/en/#film"><img src="docs/images/demo-en.webp" width="720" alt="Watch the 54-second demo"></a></p>
<p align="center"><sub>A 54-second demo, recorded on a Mac with some waits and steps trimmed. The app is shown in Chinese.</sub></p>

<p align="center">
<img src="docs/images/weather-en.webp" width="190" alt="Weather window">
<img src="docs/images/todo-en.webp" width="190" alt="To-do window">
<img src="docs/images/days-en.webp" width="190" alt="Countdown window">
<img src="docs/images/bill-en.webp" width="190" alt="Spending window">
</p>
<p align="center"><sub>Windows drawn by CuePuff. The content is sample data.</sub></p>

> [!WARNING]
> This is an early version. It controls your mouse, keyboard and apps on the instructions of a language model, and models make mistakes. Keep an eye on it, and keep backups of anything important.

## What it does

- **Works your apps.** It reads buttons and text through the accessibility API and presses them directly, often in the background, so your mouse stays yours. It falls back to screenshots when an app exposes nothing.
- **Draws interfaces.** The model writes Slint code, and CuePuff compiles it at runtime into a window or a full-screen effect. Tools can store data, read a file you pick, and be kept in a toolbox.
- **Draws your choices.** When a decision is yours, it shows the options as a picture you can click.
- **Reminds you.** One-off, daily, weekday and weekly schedules. It decides how to tell you when the time comes.
- **Listens locally.** Hold the shortcut to talk. Speech is recognised on your own computer with Whisper.
- **Takes corrections.** Cut in while it is working, without starting over.
- **Connects to MCP servers**, local or remote, on demand.

## Platform support

| System | Status |
|---|---|
| macOS 13 or later | Supported. Developed and tested on macOS 15.5 with Apple silicon |
| Windows 10 and 11, 64-bit | Supported since 0.1.0. It's newer than the Mac version, so please [report problems](https://github.com/lfl0919/cuepuff/issues) |

## Requirements

- A key for a model service with an OpenAI-compatible API. DeepSeek and Qwen are preset. A model that can see images works best, but text-only models can handle most apps.
- To build on macOS: a recent Rust toolchain (developed with 1.94), Xcode Command Line Tools and `cmake` (`brew install cmake`).

The native Claude API is not supported yet. The settings screens are only in Chinese for now.

## Install

Everything is on the [Releases](https://github.com/lfl0919/cuepuff/releases) page.

**Mac with Apple silicon:** open the `.dmg` and drag CuePuff to Applications. The app isn't notarized by Apple, so macOS blocks it the first time. Open **System Settings → Privacy & Security**, scroll down and choose **Open Anyway**. Permissions have to be granted again after each update.

**Windows:** unzip the folder and run `CuePuff.exe`. It isn't signed, so you may need to choose **More info → Run anyway**.

## Build and run

```bash
./scripts/bundle_macos.sh
open dist/CuePuff.app
```

By default the app gets an ad-hoc signature, so macOS asks for permissions again after every rebuild. If you have a signing certificate, pass its name to keep them:

```bash
SIGN_IDENTITY="Your certificate" ./scripts/bundle_macos.sh
```

On first launch, fill in your model service in the settings window, then allow Accessibility and Screen Recording when asked. Microphone access is only needed for speech, and the speech model (about 190 MB) downloads in the background.

| Mac | Windows | Action |
|---|---|---|
| `⌥ Space` | `Alt + Space` | Open or close the bar. Hold to talk |
| `⌘ ⇧ Esc` | `Ctrl + Alt + Shift + Esc` | Stop everything |

Both can be changed in settings.

## Privacy and safety

- What you say, and any screenshots or on-screen text a task needs, are sent to the model service you configured. There is no CuePuff server.
- Conversations, tools and their data stay in a local SQLite database. Your API key is kept in the macOS Keychain or Windows Credential Manager.
- The model is instructed to ask before it deletes, sends, submits or pays. This is an instruction to the model, not a technical barrier.
- A tool that has read one of your files can no longer access the network. The app enforces this.
- A local MCP server runs as a program on your computer. Only add ones you trust.

## Development

```bash
cargo test --bins
cargo clippy --all-targets
```

The design document, [docs/requirements.md](docs/requirements.md), covers architecture, behaviour and debugging switches. It is in Chinese. `desk-agent` is the project's former name and is still used for the executable, bundle identifier and data folder.

## License

[GPL-3.0-only](LICENSE)
