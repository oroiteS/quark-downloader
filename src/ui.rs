//! GPUI 桌面入口。
//!
//! 窗口默认提供直链、输出路径和并发数输入框。命令行参数仍然有效，适合
//! 脚本和拖拽启动。扫码登录协议在 `feiwu login` 命令中提供终端二维码。

use feiwu::{
    qrlogin::{default_cookie_path, load_cookie},
    DownloadConfig, DownloadEvent, Downloader,
};
use gpui::{
    actions, div, prelude::*, px, rgb, size, App, Application, Bounds, ClickEvent, Context,
    FocusHandle, KeyBinding, KeyDownEvent, MouseButton, Window, WindowBounds, WindowOptions,
};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

actions!(feiwu_input, [Paste]);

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
    url: String,
    output: String,
    threads: String,
    url_focus: FocusHandle,
    output_focus: FocusHandle,
    threads_focus: FocusHandle,
}

impl DownloaderView {
    fn new(
        snapshot: Arc<Mutex<Snapshot>>,
        url: String,
        output: String,
        threads: usize,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            snapshot,
            url,
            output,
            threads: threads.to_string(),
            url_focus: cx.focus_handle(),
            output_focus: cx.focus_handle(),
            threads_focus: cx.focus_handle(),
        }
    }

    fn on_url_key(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        edit_text(&mut self.url, event);
        cx.notify();
    }

    fn on_output_key(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        edit_text(&mut self.output, event);
        cx.notify();
    }

    fn on_threads_key(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        edit_text(&mut self.threads, event);
        self.threads.retain(|character| character.is_ascii_digit());
        cx.notify();
    }

    fn paste_url(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.url.push_str(&text.replace('\n', " "));
            cx.notify();
        }
    }

    fn paste_output(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.output.push_str(&text.replace('\n', " "));
            cx.notify();
        }
    }

    fn paste_threads(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.threads.push_str(&text);
            self.threads.retain(|character| character.is_ascii_digit());
            cx.notify();
        }
    }

    fn start_download(
        &mut self,
        _event: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let url = self.url.trim().to_owned();
        if url.is_empty() {
            self.snapshot.lock().unwrap().state = "请输入直链".into();
            cx.notify();
            return;
        }
        let output = if self.output.trim().is_empty() {
            "download.bin"
        } else {
            self.output.trim()
        };
        let threads = self.threads.parse::<usize>().unwrap_or(32).clamp(1, 2048);
        self.threads = threads.to_string();
        {
            let mut snapshot = self.snapshot.lock().unwrap();
            if matches!(snapshot.state.as_str(), "starting" | "running") {
                return;
            }
            snapshot.url = url.clone();
            snapshot.output = output.to_owned();
            snapshot.threads = threads;
            snapshot.written = 0;
            snapshot.total = 0;
            snapshot.state = "starting".into();
        }
        spawn_download(
            Arc::clone(&self.snapshot),
            url,
            PathBuf::from(output),
            threads,
        );
        cx.notify();
    }
}

impl Render for DownloaderView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let snapshot = self.snapshot.lock().unwrap().clone();
        let percent = if snapshot.total == 0 {
            0.0
        } else {
            snapshot.written as f64 * 100.0 / snapshot.total as f64
        };
        let url_focus = self.url_focus.clone();
        let output_focus = self.output_focus.clone();
        let threads_focus = self.threads_focus.clone();
        div()
            .flex()
            .flex_col()
            .gap_3()
            .p(px(24.))
            .size_full()
            .bg(rgb(0x111827))
            .text_color(rgb(0xf3f4f6))
            .child(div().text_xl().child("飞舞 · Rust + GPUI"))
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(0x9ca3af))
                    .child("输入夸克直链后点击开始下载。扫码登录请在终端运行 feiwu login。"),
            )
            .child(div().text_sm().child("直链"))
            .child(input_box(
                "url-input",
                &self.url,
                "粘贴分享直链或文件直链",
                url_focus,
                cx.listener(Self::on_url_key),
                cx.listener(Self::paste_url),
            ))
            .child(div().text_sm().child("输出路径"))
            .child(input_box(
                "output-input",
                &self.output,
                "download.bin",
                output_focus,
                cx.listener(Self::on_output_key),
                cx.listener(Self::paste_output),
            ))
            .child(div().text_sm().child("并发数"))
            .child(input_box(
                "threads-input",
                &self.threads,
                "32",
                threads_focus,
                cx.listener(Self::on_threads_key),
                cx.listener(Self::paste_threads),
            ))
            .child(
                div()
                    .id("start-download")
                    .w(px(180.))
                    .h(px(36.))
                    .p(px(8.))
                    .rounded_md()
                    .bg(rgb(0x2563eb))
                    .hover(|style| style.bg(rgb(0x1d4ed8)).cursor_pointer())
                    .on_click(cx.listener(Self::start_download))
                    .child("开始下载"),
            )
            .child(div().text_sm().child(format!(
                "当前任务  {} → {}（{} 路）",
                snapshot.url, snapshot.output, snapshot.threads
            )))
            .child(
                div()
                    .h(px(18.))
                    .w_full()
                    .rounded_md()
                    .bg(rgb(0x374151))
                    .child(
                        div()
                            .h_full()
                            .w(px((percent as f32 * 5.0).min(500.)))
                            .rounded_md()
                            .bg(rgb(0x22c55e)),
                    ),
            )
            .child(div().text_lg().child(format!(
                "{}  {:.1}%  ({}/{})",
                snapshot.state, percent, snapshot.written, snapshot.total
            )))
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(0x9ca3af))
                    .child("Range 分片、原子 .qmeta 断点账本和短体指数退避均在后台执行。"),
            )
    }
}

fn input_box(
    id: &'static str,
    value: &str,
    placeholder: &str,
    focus: FocusHandle,
    key_listener: impl Fn(&KeyDownEvent, &mut Window, &mut App) + 'static,
    paste_listener: impl Fn(&Paste, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let text = if value.is_empty() {
        placeholder.to_owned()
    } else {
        value.to_owned()
    };
    let color = if value.is_empty() {
        rgb(0x6b7280)
    } else {
        rgb(0xf3f4f6)
    };
    div()
        .id(id)
        .key_context("feiwu-input")
        .track_focus(&focus)
        .w_full()
        .h(px(36.))
        .p(px(8.))
        .rounded_md()
        .bg(rgb(0x1f2937))
        .text_color(color)
        .on_mouse_down(MouseButton::Left, move |_, window, _| window.focus(&focus))
        .on_key_down(key_listener)
        .on_action(paste_listener)
        .child(text)
}

fn edit_text(value: &mut String, event: &KeyDownEvent) {
    if event.keystroke.modifiers.control || event.keystroke.modifiers.platform {
        return;
    }
    match event.keystroke.key.as_str() {
        "backspace" => {
            value.pop();
        }
        "enter" | "tab" => {}
        _ => {
            if let Some(character) = event.keystroke.key_char.as_deref() {
                if !character.chars().any(char::is_control) {
                    value.push_str(character);
                }
            }
        }
    }
}

fn spawn_download(snapshot: Arc<Mutex<Snapshot>>, url: String, output: PathBuf, threads: usize) {
    thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().expect("创建 Tokio runtime 失败");
        runtime.block_on(async move {
            let downloader = match Downloader::new() {
                Ok(value) => value,
                Err(error) => {
                    snapshot.lock().unwrap().state = format!("error: {error}");
                    return;
                }
            };
            let cookie = load_cookie(&default_cookie_path())
                .ok()
                .flatten()
                .or_else(|| std::env::var("FEIWU_COOKIE").ok());
            let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            let state_for_events = Arc::clone(&snapshot);
            let task = tokio::spawn(async move {
                while let Some(event) = receiver.recv().await {
                    let mut snapshot = state_for_events.lock().unwrap();
                    match event {
                        DownloadEvent::Progress {
                            written,
                            total,
                            state,
                        } => {
                            snapshot.written = written;
                            snapshot.total = total;
                            snapshot.state = state;
                        }
                        DownloadEvent::Finished(_) => snapshot.state = "done".into(),
                    }
                }
            });
            let result = downloader
                .run(
                    DownloadConfig {
                        url,
                        output,
                        threads,
                        cookie,
                    },
                    sender,
                )
                .await;
            if let Err(error) = result {
                snapshot.lock().unwrap().state = format!("error: {error}");
            }
            task.await.ok();
        });
    });
}

/// 启动 GPUI 窗口。带 URL 参数时会自动开始下载，否则显示可编辑表单。
pub fn run(url: Option<String>, output: Option<PathBuf>, threads: usize) {
    let output_path = output.unwrap_or_else(|| PathBuf::from("download.bin"));
    let initial_url = url.unwrap_or_default();
    let initial = Snapshot {
        url: initial_url.clone(),
        output: output_path.display().to_string(),
        threads,
        state: if initial_url.is_empty() {
            "idle".into()
        } else {
            "starting".into()
        },
        ..Snapshot::default()
    };
    let shared = Arc::new(Mutex::new(initial.clone()));
    if !initial_url.is_empty() {
        spawn_download(
            Arc::clone(&shared),
            initial_url,
            output_path.clone(),
            threads.clamp(1, 2048),
        );
    }

    Application::new().run(move |cx: &mut App| {
        cx.bind_keys([
            KeyBinding::new("cmd-v", Paste, Some("feiwu-input")),
            KeyBinding::new("ctrl-v", Paste, Some("feiwu-input")),
        ]);
        let bounds = Bounds::centered(None, size(px(720.), px(520.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            move |_, cx| {
                let view = cx.new(|cx| {
                    DownloaderView::new(
                        Arc::clone(&shared),
                        initial.url.clone(),
                        initial.output.clone(),
                        initial.threads,
                        cx,
                    )
                });
                let weak = view.downgrade();
                cx.spawn(async move |cx| loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(250))
                        .await;
                    if weak.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                })
                .detach();
                view
            },
        )
        .expect("打开飞舞窗口失败");
        cx.activate(true);
    });
}
