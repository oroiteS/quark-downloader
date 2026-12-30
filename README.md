# 飞舞（feiwu）

夸克网盘下载器的 Rust + GPUI 重构版本。桌面端用于普通用户，命令行端用于 Linux 无桌面环境。项目名称是 `quark-download`，应用名称是 `feiwu`。

## 功能

- 扫码登录夸克并保存 Cookie
- 解析夸克分享链接，自动生成文件名
- Range 分片下载、断点续传和失败重试
- 下载任务页支持暂停、继续、清空已完成、打开下载目录和固定日志面板
- 下载历史记录
- 设置页支持深色、浅色、跟随系统，保存文件夹和并发数
- Linux、macOS、Windows 桌面包和命令行包

保存目录和并发数只在设置页配置。下载页只负责输入链接和发起下载，避免重复设置。

## 使用方式

直接启动桌面包会打开 GPUI 界面。Linux 无桌面环境可以使用命令行：

```bash
feiwu login
feiwu download '<夸克直链>' '<下载文件夹>' 32
```

`feiwu login` 会在终端渲染二维码。Cookie 默认保存到 `~/.config/feiwu/cookie`，也可以使用 `FEIWU_COOKIE` 或 `--cookie-file` 指定来源。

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
