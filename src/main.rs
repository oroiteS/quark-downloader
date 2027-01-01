//! 飞舞入口。
//!
//! 带 `gui` feature 的构建默认打开 GPUI 窗口，同时保留 `login` 和
//! `download` 子命令，方便 Linux 服务器与无桌面环境使用。未带 GUI feature
//! 的构建是纯命令行版本。

#[cfg(feature = "gui")]
mod ui;

use anyhow::{Result, anyhow};
use feiwu::{
    DownloadConfig, DownloadEvent, Downloader,
    qrlogin::{QrLogin, QrState, default_cookie_path, load_cookie, save_cookie},
    run_log::{LogLine, event_message},
};
use std::path::PathBuf;

fn main() {
    let arguments: Vec<String> = std::env::args().collect();
    let _command_mode = arguments.get(1).is_some_and(|value| {
        matches!(
            value.as_str(),
            "login" | "download" | "--help" | "-h" | "--version" | "-V"
        )
    });

    #[cfg(feature = "gui")]
    if !_command_mode {
        let url = arguments.get(1).cloned();
        let output = arguments.get(2).map(PathBuf::from);
        let threads = arguments
            .get(3)
            .and_then(|value| value.parse().ok())
            .unwrap_or(32usize);
        ui::run(url, output, threads);
        return;
    }

    let runtime = tokio::runtime::Runtime::new().expect("创建 Tokio runtime 失败");
    if let Err(error) = runtime.block_on(cli_main(&arguments)) {
        eprintln!("错误：{error:#}");
        std::process::exit(1);
    }
}

async fn cli_main(arguments: &[String]) -> Result<()> {
    match arguments.get(1).map(String::as_str) {
        Some("login") => run_login(&arguments[2..]).await,
        Some("download") => run_download_command(&arguments[2..]).await,
        Some("--help") | Some("-h") | None => {
            print_usage();
            Ok(())
        }
        Some("--version") | Some("-V") => {
            println!("feiwu {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some(url) => {
            let requested = arguments
                .get(2)
                .map(PathBuf::from)
                .unwrap_or_else(default_download_dir);
            let output = resolve_output_path(url, requested);
            let threads = arguments
                .get(3)
                .and_then(|value| value.parse().ok())
                .unwrap_or(32usize);
            run_download(url.to_owned(), output, threads, None).await
        }
    }
}

async fn run_login(arguments: &[String]) -> Result<()> {
    let cookie_path = parse_cookie_path(arguments)?.unwrap_or_else(default_cookie_path);
    println!("正在获取夸克扫码二维码…");
    let mut login = QrLogin::start().await?;
    println!("\n{}", login.render_terminal()?);
    println!(
        "请使用夸克手机客户端扫描二维码。二维码有效期约 5 分钟。\n扫码地址：{}",
        login.scan_url()
    );

    loop {
        QrLogin::wait_poll_interval().await;
        let poll = login.poll().await?;
        match poll.state {
            QrState::Waiting => eprint!("\r等待扫描…"),
            QrState::Scanned => eprint!("\r已扫描，请在手机上确认…"),
            QrState::GotTicket => {
                let ticket = poll
                    .ticket
                    .ok_or_else(|| anyhow!("扫码成功但没有 service_ticket"))?;
                eprintln!("\n正在换取登录 Cookie…");
                let cookie = login.exchange_cookie(&ticket).await?;
                save_cookie(&cookie_path, &cookie)?;
                println!("登录成功，Cookie 已保存到 {}", cookie_path.display());
                return Ok(());
            }
            QrState::Invalid => return Err(anyhow!("二维码已失效，请重新运行 feiwu login")),
            QrState::Expired => return Err(anyhow!("二维码已过期，请重新运行 feiwu login")),
            QrState::Timeout => return Err(anyhow!("扫码登录超时，请重新运行 feiwu login")),
        }
    }
}

async fn run_download_command(arguments: &[String]) -> Result<()> {
    let Some(url) = arguments.first().filter(|value| !value.starts_with('-')) else {
        print_usage();
        return Ok(());
    };
    let Some(requested) = arguments.get(1).filter(|value| !value.starts_with('-')) else {
        return Err(anyhow!("download 需要输出路径"));
    };
    let threads = arguments
        .get(2)
        .and_then(|value| value.parse().ok())
        .unwrap_or(32usize);
    let cookie_path = parse_cookie_path(arguments.get(3..).unwrap_or(&[]))?;
    let output = resolve_output_path(url, PathBuf::from(requested));
    run_download(url.clone(), output, threads, cookie_path).await
}

fn default_download_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join("Downloads"))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn resolve_output_path(url: &str, requested: PathBuf) -> PathBuf {
    let is_existing_directory = requested.is_dir();
    let has_file_extension = requested.extension().is_some();
    if is_existing_directory || !has_file_extension {
        requested.join(filename_from_url(url))
    } else {
        requested
    }
}

fn filename_from_url(value: &str) -> String {
    let candidate = url::Url::parse(value)
        .ok()
        .and_then(|url| {
            url.path_segments()
                .and_then(|mut segments| segments.next_back())
                .map(ToOwned::to_owned)
        })
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "夸克下载文件".to_owned());
    let mut name = candidate.replace('%', "_");
    name = name.replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|'], "_");
    if name.to_ascii_lowercase().ends_with(".bin") {
        name.truncate(name.len().saturating_sub(4));
        if name.is_empty() {
            name = "夸克下载文件".into();
        }
    }
    if name == "download" || name == "file" || name.len() > 180 {
        "夸克下载文件".into()
    } else {
        name
    }
}

async fn run_download(
    url: String,
    output: PathBuf,
    threads: usize,
    cookie_path: Option<PathBuf>,
) -> Result<()> {
    let cookie = match cookie_path {
        Some(path) => load_cookie(&path)?,
        None => load_cookie(&default_cookie_path())?.or_else(|| std::env::var("FEIWU_COOKIE").ok()),
    };
    let downloader = Downloader::new()?;
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        downloader
            .run(
                DownloadConfig {
                    url,
                    output,
                    threads,
                    cookie,
                    pause: None,
                    cancel: None,
                },
                sender,
            )
            .await
    });
    while let Some(event) = receiver.recv().await {
        if let Some((level, message)) = event_message(&event) {
            eprintln!("{}", LogLine::new(level, &message).text);
            continue;
        }
        match event {
            DownloadEvent::Progress {
                written,
                total,
                state,
            } => {
                let percent = if total == 0 {
                    0.0
                } else {
                    written as f64 * 100.0 / total as f64
                };
                eprintln!("\r{state}: {written}/{total} ({percent:.1}%)");
            }
            DownloadEvent::Finished(result) => println!(
                "\n下载完成：{}（{} 个分片）",
                result.output.display(),
                result.segments
            ),
            DownloadEvent::Planned { .. }
            | DownloadEvent::CheckpointWarning(_)
            | DownloadEvent::CheckpointRestored
            | DownloadEvent::Reconnecting { .. }
            | DownloadEvent::Retry { .. } => {}
        }
    }
    task.await??;
    Ok(())
}

fn parse_cookie_path(arguments: &[String]) -> Result<Option<PathBuf>> {
    let mut iter = arguments.iter();
    while let Some(value) = iter.next() {
        if value == "--cookie-file" {
            let path = iter
                .next()
                .ok_or_else(|| anyhow!("--cookie-file 缺少路径"))?;
            return Ok(Some(PathBuf::from(path)));
        }
        if let Some(path) = value.strip_prefix("--cookie-file=") {
            return Ok(Some(PathBuf::from(path)));
        }
    }
    Ok(None)
}

fn print_usage() {
    println!("飞舞 Rust 下载器\n\n用法：");
    println!("  feiwu                  打开图形界面");
    println!("  feiwu <直链> [下载文件夹] [线程数] 直接下载");
    println!("  feiwu login [--cookie-file PATH] 终端二维码扫码登录");
    println!("  feiwu download <直链> <下载文件夹> [线程数] [--cookie-file PATH]");
    println!("\n环境变量：FEIWU_COOKIE_FILE 可设置默认 Cookie 文件路径");
}
