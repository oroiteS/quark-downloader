//! 程序入口。默认提供无界面的命令行下载，GitHub Actions 的 `gui` feature 提供 GPUI 桌面窗口。

#[cfg(feature = "gui")]
mod ui;

/// 启动下载器。GUI 构建从命令行读取参数后打开 GPUI，核心构建直接运行一次下载。
fn main() {
    let arguments: Vec<String> = std::env::args().collect();
    let url = arguments.get(1).cloned();
    let output = arguments.get(2).map(std::path::PathBuf::from);
    let threads = arguments.get(3).and_then(|value| value.parse().ok()).unwrap_or(32usize);

    #[cfg(feature = "gui")]
    {
        ui::run(url, output, threads);
        return;
    }

    #[cfg(not(feature = "gui"))]
    {
        let Some(url) = url else {
            eprintln!("用法: feiwu <直链> <输出文件> [线程数]");
            return;
        };
        let output = output.unwrap_or_else(|| std::path::PathBuf::from("download.bin"));
        let runtime = tokio::runtime::Runtime::new().expect("创建 Tokio runtime 失败");
        runtime.block_on(async move {
            let downloader = feiwu::Downloader::new()?;
            let (events, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            let task = tokio::spawn(downloader.run(feiwu::DownloadConfig { url, output, threads, cookie: None }, events));
            while let Some(event) = receiver.recv().await {
                if let feiwu::DownloadEvent::Progress { written, total, state } = event {
                    eprintln!("{state}: {written}/{total}");
                }
            }
            task.await??;
            Ok(())
        }).expect("下载失败");
    }
}
