# Codex Thread Title

[English](README.md) | [简体中文](README.zh-CN.md)

Codex Thread Title 通过为每个 Codex 对话线程分配简短标题，让终端里的工作始终清晰可辨。它会根据首个用户请求立即生成本地标题，也可以随着当前工作阶段变化定期刷新标题。

## 为什么做这个

我在 tmux 里使用 Codex CLI，并开启了 thread title。结果默认显示的却是当前 session 的 UUID；它不会像网页版那样自动总结每个对话（当然，网页版的总结功能本身也挺垃圾）。

所以执行 `codex resume` 后，眼前就是一堆 UUID。你只能按 `Ctrl+E` 展开选中的 session，才知道里面到底在做什么。Codex CLI 确实提供了 `/rename`，可以手动给 session 命名，但是明明都已经在用大模型了，为什么还要我手动干这种事？这不是很蠢吗？

于是我做了这个 hook：它会自动总结首个请求，并随着当前工作阶段变化刷新标题，让 tmux 里的 session 始终可辨认，免去上面那一切困扰。在自己的赛博农场里成为真正的 lord。Crack your whip!

这个仓库是一个 Codex 插件，同时也是一个小型仓库 marketplace。它面向 Linux 和 WSL，要求 Python 3.11 或更高版本。tmux 不是必需的，但可以增强进程到 pane 的归属检查。

## 演示

<p align="center">
  <img src="demo/thread-title-demo.gif" alt="Codex Thread Title tmux 演示" width="900">
</p>

这段录制是当前附着的 Windows Terminal Preview 会话中，临时 2x2 window 左下 pane 的真实像素。它保留了实时 WSL 终端背景、字体、Codex TUI、pane 标题和 tmux 状态栏。pane 上方额外保留了一行终端空间，避免标题贴在裁剪边缘；纤细且上下留有余量的红框会跟随变化中的 thread title。标题会从首个 prompt 更新到第二阶段对话；GIF 将两段真实像素加速到十秒以内，而 cast 保留原始终端时序。

可复现的录制脚本不会触碰已有 window 和 pane。它需要 `tmux`、`codex`、`asciinema`、`ffmpeg`、`ffprobe`、`jq`、PowerShell，以及支持 `gdigrab` 的 Windows `ffmpeg.exe`。同时必须在 Codex 中启用并信任本插件：

```sh
./demo/record-demo.sh --client /dev/pts/0 --reference-pane %3
```

录制器默认使用插件的本地摘要模式，因此没有外部 provider 配额时也能复现。设置 `CODEX_THREAD_TITLE_DEMO_SUMMARY_MODE=auto` 可以改为测试配置中的模型 provider。录制时请保持 Windows Terminal Preview 可见。

原始录制文件是 [`demo/thread-title-demo.cast`](demo/thread-title-demo.cast)，可以用 `asciinema play demo/thread-title-demo.cast` 回放。

## 从 GitHub 安装

添加仓库 marketplace 并安装插件：

```sh
codex plugin marketplace add LeeKai233/codex-thread-title
codex plugin add codex-thread-title@codex-thread-title
```

在 Codex 中打开 `/hooks`，检查并信任这两个命令 hook，然后开始一个新 thread。插件自带的 hook 安装后不会自动获得信任。

## 本地开发安装

从本仓库 checkout 目录执行：

```sh
codex plugin marketplace add /absolute/path/to/codex-thread-title
codex plugin add codex-thread-title@codex-thread-title
```

修改插件后，请刷新已配置的 marketplace，重新安装插件，并启动一个新 thread，让 Codex 加载新的插件缓存。

## 配置

当当前 Codex provider 及其配置的环境变量可用时，默认模式会使用模型摘要；否则会使用本地标题并继续运行，不产生错误。配置文件可以放在：

`$XDG_CONFIG_HOME/codex-thread-title/config.toml`

名为 `CODEX_THREAD_TITLE_*` 的环境变量会覆盖配置文件设置。支持的文件配置项见 [`config.example.toml`](config.example.toml)。可配置内容包括标题语言、模型、provider、API base、API key 环境变量名、摘要模式、刷新间隔、标题最大长度和状态保留时间。`auto` 模式会使用第一个存在可用 key 的 Codex provider；没有 key 时回退到本地标题。`local` 模式永远不会发起 provider 请求。

模型摘要会把裁剪后的对话片段发送给配置的 provider，并消耗 provider token。本地标题不会发起网络请求。API key 只从环境变量读取。

## 可选的持久 scheduler

插件会根据 hook 活动自动启动一个持久 scheduler。scheduler 使用数据目录锁保护，因此重复的 hook 事件不会为每个事件创建一个进程。希望使用常驻用户服务的 Linux 用户，可以通过随附的安装器安装 `plugins/codex-thread-title/systemd/` 中的版本化 unit。

检查本地安装时，可以使用诊断命令：

```sh
python3 plugins/codex-thread-title/scripts/codex_thread_title.py doctor --json
```

## 开发

```sh
python3 -m unittest discover -s tests -p 'test_*.py' -v
python3 -m compileall -q plugins tests
ruff check plugins tests
```

插件运行时只使用 Python 标准库。

## 数据位置

插件通过 `CODEX_HOME` 读取 Codex 配置和 session 数据，但会把自己的状态、任务、日志、scheduler 锁和 provider 健康数据写入 `PLUGIN_DATA`，或者写入用户状态目录回退位置。运行时数据不会提交到本仓库。`doctor` 命令会打印这两个根目录，便于发现部署路径错误。
