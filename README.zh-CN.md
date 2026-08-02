# Codex Thread Title

[English](README.md) | [简体中文](README.zh-CN.md)

Codex Thread Title 通过为每个 Codex 对话线程分配简短标题，让终端里的工作始终清晰可辨。它会根据首个用户请求立即生成本地标题，也可以随着当前工作阶段变化定期刷新标题。

## 为什么做这个

我在 tmux 里使用 Codex CLI，并开启了 thread title。结果默认显示的却是当前 session 的 UUID；它不会像网页版那样自动总结每个对话（当然，网页版的总结功能本身也挺垃圾）。

所以执行 `codex resume` 后，眼前就是一堆 UUID。你只能按 `Ctrl+E` 展开选中的 session，才知道里面到底在做什么。Codex CLI 确实提供了 `/rename`，可以手动给 session 命名，但是明明都已经在用大模型了，为什么还要我手动干这种事？这不是很蠢吗？

于是我做了这个 hook：它会自动总结首个请求，并随着当前工作阶段变化刷新标题，让 tmux 里的 session 始终可辨认，免去上面那一切困扰。在自己的赛博农场里成为真正的 lord。Crack your whip!

这个仓库是一个 Codex 插件，同时也是一个小型仓库 marketplace。运行时现在是
Rust 二进制 `codex-thread-title`，支持 Windows x64、Linux x64 和 WSL x64。标题和调度
不依赖 tmux；在 Linux 上有 tmux 时，额外的 pane 元数据可以增强归属诊断。

每个 Codex 会话都会根据 `CODEX_HOME`、仓库路径和可选 runtime id 隔离状态，因而不同
Windows Terminal tab、WSL shell 或 checkout 不会串标题。Windows 使用独立的
loopback app-server 和官方 `codex --remote`；Linux/WSL 继续使用现有 Unix
app-server daemon。

## 演示

<p align="center">
  <img src="demo/thread-title-demo.gif" alt="Codex Thread Title tmux 演示" width="900">
</p>

这段录制是当前附着的 Windows Terminal Preview 会话中，临时 2x2 window 左下 pane 的真实像素。它保留了实时 WSL 终端背景、字体、Codex TUI、pane 标题和 tmux 状态栏。pane 上方额外保留了一行终端空间，避免标题贴在裁剪边缘；纤细且上下留有余量的红框会跟随变化中的 thread title。标题会从首个 prompt 更新到第二阶段对话；GIF 将两段真实像素加速到十秒以内，而 cast 保留原始终端时序。

可复现的录制脚本不会触碰已有 window 和 pane。它需要把 Rust 二进制
`codex-thread-title` 放在 `PATH` 中（或设置 `CODEX_THREAD_TITLE_BINARY`），还需要
`tmux`、`codex`、`asciinema`、`ffmpeg`、`ffprobe`、`jq`、PowerShell，以及支持
`gdigrab` 的 Windows `ffmpeg.exe`。同时必须在 Codex 中启用并信任本插件：

```sh
./demo/record-demo.sh --client /dev/pts/0 --reference-pane %3
```

录制器默认使用插件的本地摘要模式，因此没有外部 provider 配额时也能复现。设置 `CODEX_THREAD_TITLE_DEMO_SUMMARY_MODE=auto` 可以改为测试配置中的模型 provider。录制时请保持 Windows Terminal Preview 可见。

原始录制文件是 [`demo/thread-title-demo.cast`](demo/thread-title-demo.cast)，可以用 `asciinema play demo/thread-title-demo.cast` 回放。

## 从 GitHub 安装

先安装匹配的 `codex-thread-title`。WSL/Linux：

```sh
curl -fsSL https://raw.githubusercontent.com/LeeKai233/codex-thread-title/main/install.sh | bash
```

Windows PowerShell：

```powershell
irm https://raw.githubusercontent.com/LeeKai233/codex-thread-title/main/install.ps1 | iex
```

安装器会校验 GitHub Release 附带的 SHA256 文件，并把 `codex-thread-title`/`codex-thread-title.exe`
放进用户级 bin 目录。然后添加仓库 marketplace 并安装插件：

```sh
codex plugin marketplace add LeeKai233/codex-thread-title
codex plugin add codex-thread-title@codex-thread-title
```

在 Codex 中打开 `/hooks`，检查并信任这两个 `codex-thread-title` 命令 hook，然后开始一个
新 thread。插件自带的 hook 安装后不会自动获得信任。

这几个命令的职责不同：

| 命令 | 作用 |
| --- | --- |
| `codex-thread-title hook ...` | Codex 在 `UserPromptSubmit` 和 `Stop` 事件时自动调用的标题运行时。 |
| `codex-thread-title scheduler` | 由 hook 启动的后台任务处理器。 |
| `codex-thread-title windows ...` | 可选的 Windows 启动器，使用独立 app-server 和 `codex --remote`。 |

你不需要手动运行 `hook`。普通 WSL/Linux `codex` 会从 `PATH` 调用标题运行时；
`windows` 只用于原生 Windows Terminal 会话。

从 0.2.0 之前的 checkout 升级时，需要先安装新二进制，再重新安装插件，让 Codex
刷新缓存中的 `hooks.json`。新插件不会调用旧的 `ctcodex` 二进制。

## 本地开发安装

从本仓库 checkout 目录执行：

```sh
codex plugin marketplace add /absolute/path/to/codex-thread-title
codex plugin add codex-thread-title@codex-thread-title
```

修改插件后，请刷新已配置的 marketplace，重新安装插件，并启动一个新 thread，让
Codex 加载新的插件缓存。本地调试二进制时执行 `cargo build --release`，并把
`target/release/codex-thread-title`（或 `codex-thread-title.exe`）加入 `PATH`。

## 配置

当当前 Codex provider 及其配置的环境变量可用时，默认模式会使用模型摘要；否则会使用本地标题并继续运行，不产生错误。配置文件可以放在：

Linux/WSL 使用 `$XDG_CONFIG_HOME/codex-thread-title/config.toml`，Windows 使用
`%APPDATA%\\codex-thread-title\\config.toml`。

名为 `CODEX_THREAD_TITLE_*` 的环境变量会覆盖配置文件设置。支持的文件配置项见 [`config.example.toml`](config.example.toml)。可配置内容包括标题语言、模型、provider、API base、API key 环境变量名、摘要模式、刷新间隔、标题最大长度和状态保留时间。`auto` 模式会使用第一个存在可用 key 的 Codex provider；没有 key 时回退到本地标题。`local` 模式永远不会发起 provider 请求。

`max_title_length` 是软目标，不是强制截断边界：为保持短语完整，标题可以超过该长度，
默认不会超过 64 个字符的安全上限；显式配置更大的值时也会采用该更大边界。模型返回
过长结果时会丢弃本次更新，保留原有标题。

模型摘要会把裁剪后的对话片段发送给配置的 provider，并消耗 provider token。本地标题不会发起网络请求。API key 只从环境变量读取。

## 可选的持久 scheduler

插件会根据 hook 活动自动启动一个持久 `codex-thread-title scheduler`。scheduler 使用跨
平台数据目录锁保护，因此重复的 hook 事件不会为每个事件创建一个进程。希望使
用常驻用户服务的 Linux 用户，可以通过随附的安装器安装
`plugins/codex-thread-title/systemd/` 中的版本化 unit。Windows 不需要服务；每
次 `codex-thread-title windows` 都会拥有自己的 loopback app-server。

检查本地安装时，可以使用诊断命令：

```sh
codex-thread-title doctor --json
```

安装器替换二进制后会重启已经发现的 managed scheduler。如果手动升级二进制，
请运行 `codex-thread-title scheduler --restart`，避免常驻进程继续执行旧版本。

## 开发

```sh
cargo fmt --all -- --check
cargo test --locked
cargo build --release
```

运行时、hooks、测试、CI 和 demo 全部由 Rust 实现。tmux 仍然是可选项：它可以提供
pane 元数据来增强归属诊断，但标题和调度不依赖 tmux。

## 数据位置

插件通过 `CODEX_HOME` 读取 Codex 配置和 session 数据，但会把自己的状态、任务、日志和 scheduler/claim 锁写入 `PLUGIN_DATA`，或者写入平台用户状态目录回退位置。在该目录下，Rust runtime 会按 `CODEX_HOME`、cwd 和 `CODEX_THREAD_TITLE_RUNTIME` 生成 `workspaces/<hash>/` 分区。运行时数据不会提交到本仓库；`doctor` 命令会打印当前 workspace key 和两个根目录，便于发现部署路径错误。

首次访问时，如果旧的 `thread-title-state/*.json` 中的 cwd 与当前 workspace
一致，runtime 会把它迁移到新分区，并将原文件移到
`thread-title-state/migrated/`。

## Windows 模式

从 Windows Terminal 启动 Codex：

```powershell
codex-thread-title windows
codex-thread-title windows resume <thread-id>
```

wrapper 会启动 `codex app-server --listen ws://127.0.0.1:0`，把分配到的
loopback URL 传给 `codex --remote`，并导出给 hooks。Codex 退出时该 app-server
也会关闭。普通 WSL `codex` 仍使用 Unix socket daemon；在 WSL 中
`codex-thread-title windows` 只是可选入口。

`codex-thread-title config ensure-title` 只会在 Codex `[tui].terminal_title` 缺少时补入
`spinner`、`thread` 和 `project`，已有的 title 字段会保留。

查询默认只看当前 workspace。需要跨 tab/仓库查找时，可使用
`codex-thread-title list --all`、`codex-thread-title find --all <text>` 或
`codex-thread-title resume --all <title>`，它们会搜索同一 `PLUGIN_DATA` 下的全部隔离
workspace。
