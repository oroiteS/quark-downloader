# 飞舞（feiwu）

夸克网盘下载器的 Rust + GPUI 重构版本。桌面端用于普通用户，命令行端用于 Linux 无桌面环境。项目名称是 `quark-download`，应用名称是 `feiwu`。

## 功能

- 扫码登录夸克，桌面端自动更新并保存登录信息
- 解析夸克分享链接，浏览「我的网盘」，批量下载文件和文件夹
- Range 分片下载、断点续传和失败重试。桌面端可为分享和网盘文件重新获取过期的下载地址
- 下载任务页支持暂停、继续、清空已完成、打开下载目录和固定日志面板
- 下载历史记录
- 设置页支持深色、浅色、跟随系统，保存文件夹和并发数
- Linux、macOS、Windows 桌面包和命令行包

保存目录和并发数只在设置页配置。下载页只负责输入链接和发起下载，避免重复设置。

## 使用方式

打开桌面应用后，粘贴分享链接并点击「解析」，或登录后进入「我的网盘」。

- 文件夹始终排在前面。列表默认按名称升序排列，点击「名称升序」可切换为降序，再点一次恢复升序。应用会记住上次的选择。
- 单击选中一项，双击进入文件夹。
- 按住 Windows 或 Linux 的 Ctrl 键、macOS 的 Command 键逐项点击，可以添加或取消选择。按住 Shift 点击另一项可选中连续的一段。
- 点击「下载选中」只下载所选内容。点击「下载全部」会下载当前目录中的所有文件，包括子文件夹里的文件。下载时保留目录结构。

Linux 无桌面环境可以使用命令行：

```bash
feiwu login
feiwu download '<夸克直链>' '<下载文件夹>' 32
```

`feiwu login` 会在终端渲染二维码。Cookie 默认保存到 `~/.config/feiwu/cookie`，也可以使用 `FEIWU_COOKIE` 或 `--cookie-file` 指定来源。

## 长时间下载与登录

桌面端运行时每 90 分钟尝试续期。遇到登录校验失败，会先更新登录信息并重试一次。长期凭据被撤销或失效后，仍需扫码。通过环境变量提供的登录信息只在内存中更新。

分享和网盘文件遇到临时地址失效或网络中断，桌面端会尝试重新取链。支持分片的文件从已写位置继续，服务器不支持分片时需从头下载。连续 12 次重连仍无进展会停止重试。手工粘贴的直链没有原始文件信息，过期后需提供新地址。

## 构建约定

Rust 项目禁止在本地编译。所有 Rust 测试、桌面构建和命令行打包统一由 `.github/workflows/rust-release.yml` 执行。

推送 `refactor/rust-gpui` 后，GitHub Actions 会生成以下产物：

- macOS `feiwu-macos`，包含 DMG
- Windows `feiwu-windows-x86_64`，包含 EXE 和 portable.zip
- Linux `feiwu-linux-x86_64`，包含 AppImage 和 tar.gz
- macOS、Windows、Linux 命令行压缩包

macOS 包使用临时签名，暂未接入 Apple Developer ID 和公证。首次打开若被系统拦截，可以在系统设置中允许打开，或清除下载隔离标记。

## 图标

应用图标固定使用 [assets/icon.png](assets/icon.png)。Windows 图标由 `build.rs` 生成，macOS 和 Linux 包也使用同一张图标。
