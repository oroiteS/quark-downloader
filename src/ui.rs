//! GPUI 桌面视图。参数沿用 CLI，避免把协议逻辑耦合到文本编辑控件。

use feiwu::{DownloadConfig, DownloadEvent, Downloader};
use gpui::{App, Application, Bounds, Context, Window, WindowBounds, WindowOptions, div, prelude::*, px, rgb, size};
use std::{path::PathBuf, sync::{Arc, Mutex}, thread, time::Duration};

#[derive(Debug, Default, Clone)]
struct Snapshot {
    url: String,
    output: String,
    threads: usize,
    written: u64,
    total: u64,
    state: String,
}

struct DownloaderView {
    snapshot: Arc<Mutex<Snapshot>>,
}

impl Render for DownloaderView {
    /// 渲染任务概要和进度，下载线程通过共享快照驱动下一帧。
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let snapshot = self.snapshot.lock().unwrap().clone();
        let percent = if snapshot.total == 0 { 0.0 } else { snapshot.written as f64 * 100.0 / snapshot.total as f64 };
        div()
            .flex().flex_col().gap_3().p(px(24.)).size_full().bg(rgb(0x111827)).text_color(rgb(0xf3f4f6))
            .child(div().text_xl().child("飞舞 · Rust + GPUI"))
            .child(div().text_sm().child(format!("直链  {}", snapshot.url)))
            .child(div().text_sm().child(format!("输出  {}", snapshot.output)))
            .child(div().text_sm().child(format!("并发  {}", snapshot.threads)))
            .child(div().h(px(18.)).w_full().rounded_md().bg(rgb(0x374151)).child(div().h_full().w(px((percent as f32 * 5.0).min(500.))).rounded_md().bg(rgb(0x22c55e))))
            .child(div().text_lg().child(format!("{}  {:.1}%  ({}/{})", snapshot.state, percent, snapshot.written, snapshot.total)))
            .child(div().text_sm().text_color(rgb(0x9ca3af)).child("算法采用 Range 分片、原子 .qmeta 断点账本和短体指数退避。"))
    }
}

/// 启动 GPUI 窗口，并在独立 Tokio 线程执行下载。
pub fn run(url: Option<String>, output: Option<PathBuf>, threads: usize) {
    let output_path = output.unwrap_or_else(|| PathBuf::from("download.bin"));
    let initial = Snapshot {
        url: url.clone().unwrap_or_else(|| "未提供直链（启动参数 1）".into()),
        output: output_path.display().to_string(),
        threads,
        state: if url.is_some() { "starting".into() } else { "idle".into() },
        ..Snapshot::default()
    };
    let shared = Arc::new(Mutex::new(initial));
    let worker_state = Arc::clone(&shared);
    if let Some(url) = url {
        let output = output_path.clone();
        thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().expect("创建 Tokio runtime 失败");
            runtime.block_on(async move {
                let downloader = match Downloader::new() {
                    Ok(value) => value,
                    Err(error) => { worker_state.lock().unwrap().state = format!("error: {error}"); return; }
                };
                let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
                let state_for_events = Arc::clone(&worker_state);
                let task = tokio::spawn(async move {
                    while let Some(event) = receiver.recv().await {
                        let mut snapshot = state_for_events.lock().unwrap();
                        match event {
                            DownloadEvent::Progress { written, total, state } => { snapshot.written = written; snapshot.total = total; snapshot.state = state; }
                            DownloadEvent::Finished(_) => snapshot.state = "done".into(),
                        }
                    }
                });
                let result = downloader.run(DownloadConfig { url, output, threads, cookie: None }, sender).await;
                if let Err(error) = result { worker_state.lock().unwrap().state = format!("error: {error}"); }
                task.await.ok();
            });
        });
    }

    Application::new().run(move |cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(680.), px(360.)), cx);
        cx.open_window(WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() }, move |_, cx| {
            let view = cx.new(|_| DownloaderView { snapshot: Arc::clone(&shared) });
            let weak = view.downgrade();
            cx.spawn(async move |cx| {
                loop {
                    cx.background_executor().timer(Duration::from_millis(250)).await;
                    if weak.update(cx, |_, cx| cx.notify()).is_err() { break; }
                }
            }).detach();
            view
        }).detach_and_log_err(cx);
        cx.activate(true);
    });
}
