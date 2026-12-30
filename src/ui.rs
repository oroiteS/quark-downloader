//! GPUI 桌面入口。
//!
//! 窗口默认提供直链、输出路径和并发数输入框。命令行参数仍然有效，适合
//! 脚本和拖拽启动。桌面端和命令行共用同一套扫码登录协议。

use feiwu::{
    qrlogin::{default_cookie_path, load_cookie, save_cookie, QrLogin, QrState},
    DownloadConfig, DownloadEvent, Downloader,
};
use gpui::{
    actions, div, prelude::*, px, rgb, rgba, size, App, Application, Bounds, ClickEvent, Context,
    FocusHandle, KeyBinding, KeyDownEvent, MouseButton, Window, WindowBounds, WindowOptions,
};
use std::{
    path::{Path, PathBuf},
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
    logged_in: bool,
}

#[derive(Debug, Default, Clone)]
struct LoginSnapshot {
    qr: String,
    scan_url: String,
    state: String,
    visible: bool,
    busy: bool,
    success: bool,
}

struct DownloaderView {
    snapshot: Arc<Mutex<Snapshot>>,
    login: Arc<Mutex<LoginSnapshot>>,
    url: String,
    output: String,
    threads: String,
    url_focus: FocusHandle,
    output_focus: FocusHandle,
    threads_focus: FocusHandle,
    active_tab: String,
}

impl DownloaderView {
    fn new(
        snapshot: Arc<Mutex<Snapshot>>,
        login: Arc<Mutex<LoginSnapshot>>,
        url: String,
        output: String,
        threads: usize,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            snapshot,
            login,
            url,
            output,
            threads: threads.to_string(),
            url_focus: cx.focus_handle(),
            output_focus: cx.focus_handle(),
            threads_focus: cx.focus_handle(),
            active_tab: "下载任务".into(),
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

    fn start_login(&mut self, _event: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let mut login = self.login.lock().unwrap();
        if login.busy {
            return;
        }
        login.visible = true;
        login.busy = true;
        login.success = false;
        login.qr.clear();
        login.scan_url.clear();
        login.state = "正在获取二维码…".into();
        let state = Arc::clone(&self.login);
        drop(login);
        spawn_qr_login(state);
        cx.notify();
    }

    fn close_login(&mut self, _event: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.login.lock().unwrap().visible = false;
        cx.notify();
    }

    fn choose_output(&mut self, _event: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let directory = Path::new(&self.output)
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let suggested = Path::new(&self.output)
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned);
        let receiver = cx.prompt_for_new_path(&directory, suggested.as_deref());
        cx.spawn(async move |view, cx| {
            if let Ok(Ok(Some(path))) = receiver.await {
                let _ = view.update(cx, |view, cx| {
                    view.output = path.display().to_string();
                    cx.notify();
                });
            }
        })
        .detach();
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
        let login = self.login.lock().unwrap().clone();
        let percent = if snapshot.total == 0 {
            0.0
        } else {
            snapshot.written as f64 * 100.0 / snapshot.total as f64
        };
        let progress_width = if snapshot.total == 0 {
            0.0
        } else {
            (percent as f32 * 4.0).min(400.0)
        };
        let state_color = if snapshot.state.starts_with("error") {
            rgb(0xf87171)
        } else if matches!(snapshot.state.as_str(), "done") {
            rgb(0x34d399)
        } else {
            rgb(0x93a4bf)
        };
        let logged_in = snapshot.logged_in || login.success;
        let login_text = if logged_in { "已登录" } else { "未登录" };
        let login_color = if logged_in {
            rgb(0x34d399)
        } else {
            rgb(0xfbbf24)
        };
        let displayed_state = if snapshot.state.is_empty() {
            "等待开始".to_owned()
        } else {
            snapshot.state.clone()
        };
        let displayed_output = if snapshot.output.is_empty() {
            "暂无任务".to_owned()
        } else {
            snapshot.output.clone()
        };
        let active_tab = self.active_tab.clone();
        let url_focus = self.url_focus.clone();
        let output_focus = self.output_focus.clone();
        let threads_focus = self.threads_focus.clone();
        let login_modal = if login.visible {
            let qr_content = if login.qr.is_empty() {
                "正在准备二维码…".to_owned()
            } else {
                login.qr.clone()
            };
            let state_color = if login.success {
                rgb(0x34d399)
            } else if login.state.contains("失败") || login.state.contains("失效") {
                rgb(0xf87171)
            } else {
                rgb(0xaec4e8)
            };
            div()
                .absolute()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(rgba(0x020617c7))
                .child(
                    div()
                        .w(px(570.))
                        .p(px(26.))
                        .flex()
                        .flex_col()
                        .gap_4()
                        .rounded_xl()
                        .bg(rgb(0x131f35))
                        .border_1()
                        .border_color(rgb(0x36537d))
                        .child(
                            div()
                                .flex()
                                .justify_between()
                                .items_center()
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .child(div().text_xl().child("扫码登录夸克"))
                                        .child(div().text_sm().text_color(rgb(0x7183a3)).child(
                                            "使用夸克手机客户端扫描二维码，登录状态会自动保存",
                                        )),
                                )
                                .child(
                                    div()
                                        .id("close-login")
                                        .px(px(10.))
                                        .py(px(6.))
                                        .rounded_md()
                                        .text_sm()
                                        .text_color(rgb(0xaec4e8))
                                        .hover(|style| style.bg(rgb(0x1a2a46)).cursor_pointer())
                                        .on_click(cx.listener(Self::close_login))
                                        .child("关闭"),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_center()
                                .items_center()
                                .h(px(250.))
                                .overflow_hidden()
                                .p(px(12.))
                                .rounded_lg()
                                .bg(rgb(0x0b1120))
                                .text_color(rgb(0xf8fafc))
                                .font_family("Menlo")
                                .text_size(px(6.))
                                .line_height(px(6.))
                                .child(qr_content),
                        )
                        .child(div().text_sm().text_color(state_color).child(
                            if login.state.is_empty() {
                                "等待扫码…".to_owned()
                            } else {
                                login.state.clone()
                            },
                        ))
                        .child(div().text_xs().text_color(rgb(0x7183a3)).child(
                            if login.scan_url.is_empty() {
                                "二维码将在这里显示".to_owned()
                            } else {
                                "二维码有效期约 5 分钟，过期后可重新打开".to_owned()
                            },
                        )),
                )
        } else {
            div()
        };

        div()
            .size_full()
            .flex()
            .bg(rgb(0x0b1120))
            .text_color(rgb(0xf8fafc))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w(px(228.))
                    .h_full()
                    .p(px(20.))
                    .gap_3()
                    .bg(rgb(0x111a2e))
                    .border_r_1()
                    .border_color(rgb(0x1f2d46))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .w(px(42.))
                                    .h(px(42.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_lg()
                                    .bg(rgb(0x4f7cff))
                                    .text_xl()
                                    .child("飞"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(div().text_lg().child("飞舞"))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(0x7183a3))
                                            .child("QUARK DOWNLOADER"),
                                    ),
                            ),
                    )
                    .child(div().h(px(28.)))
                    .child(div().text_xs().text_color(rgb(0x7183a3)).child("工作区"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .w_full()
                            .h(px(42.))
                            .px(px(12.))
                            .rounded_lg()
                            .bg(if active_tab == "下载任务" {
                                rgb(0x1f3b73)
                            } else {
                                rgb(0x111a2e)
                            })
                            .text_color(if active_tab == "下载任务" {
                                rgb(0xdbeafe)
                            } else {
                                rgb(0x93a4bf)
                            })
                            .child(div().text_lg().child("↓"))
                            .child(div().text_sm().child("下载任务")),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .w_full()
                            .h(px(42.))
                            .px(px(12.))
                            .rounded_lg()
                            .text_color(rgb(0x93a4bf))
                            .child(div().text_lg().child("◷"))
                            .child(div().text_sm().child("下载记录")),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .w_full()
                            .h(px(42.))
                            .px(px(12.))
                            .rounded_lg()
                            .text_color(rgb(0x93a4bf))
                            .child(div().text_lg().child("⚙"))
                            .child(div().text_sm().child("设置")),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .p(px(14.))
                            .rounded_lg()
                            .bg(rgb(0x17243b))
                            .border_1()
                            .border_color(rgb(0x263957))
                            .child(div().text_xs().text_color(rgb(0x7183a3)).child("账号状态"))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(div().w(px(8.)).h(px(8.)).rounded_full().bg(login_color))
                                    .child(div().text_sm().child(login_text)),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(0x7183a3))
                                    .child("Cookie 自动从本机配置读取"),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x52627d))
                            .child("v0.2.0 · Rust + GPUI"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .p(px(28.))
                    .gap_4()
                    .id("main-scroll")
                    .overflow_scroll()
                    .child(
                        div()
                            .flex()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(div().text_2xl().child("下载任务"))
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(rgb(0x7183a3))
                                            .child("把夸克直链交给飞舞，剩下的交给高性能分片引擎"),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .px(px(12.))
                                    .py(px(8.))
                                    .rounded_lg()
                                    .bg(rgb(0x17243b))
                                    .border_1()
                                    .border_color(rgb(0x263957))
                                    .text_sm()
                                    .text_color(login_color)
                                    .child(div().child("●"))
                                    .child(login_text),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_4()
                            .p(px(22.))
                            .rounded_xl()
                            .bg(rgb(0x131f35))
                            .border_1()
                            .border_color(rgb(0x223451))
                            .child(
                                div()
                                    .flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap_1()
                                            .child(div().text_xl().child("新建下载"))
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .text_color(rgb(0x7183a3))
                                                    .child("支持夸克分享直链和文件直链"),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(0x7183a3))
                                            .child("STEP 1 / 1"),
                                    ),
                            )
                            .child(field_label("夸克直链", "必填"))
                            .child(input_box(
                                "url-input",
                                &self.url,
                                "粘贴分享直链或文件直链",
                                url_focus,
                                cx.listener(Self::on_url_key),
                                cx.listener(Self::paste_url),
                            ))
                            .child(
                                div()
                                    .flex()
                                    .gap_3()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap_2()
                                            .flex_1()
                                            .child(field_label("保存到", "本地路径"))
                                            .child(input_box(
                                                "output-input",
                                                &self.output,
                                                "download.bin",
                                                output_focus,
                                                cx.listener(Self::on_output_key),
                                                cx.listener(Self::paste_output),
                                            ))
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .justify_between()
                                                .gap_2()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(rgb(0x7183a3))
                                                        .child("可直接输入路径，也可以使用系统保存对话框"),
                                                )
                                                .child(
                                                    div()
                                                        .id("choose-output")
                                                        .px(px(10.))
                                                        .py(px(6.))
                                                        .rounded_md()
                                                        .border_1()
                                                        .border_color(rgb(0x2b4165))
                                                        .text_xs()
                                                        .text_color(rgb(0xaec4e8))
                                                        .hover(|style| {
                                                            style.bg(rgb(0x1a2a46)).cursor_pointer()
                                                        })
                                                        .on_click(cx.listener(Self::choose_output))
                                                        .child("选择文件"),
                                                ),
                                        ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap_2()
                                            .w(px(150.))
                                            .child(field_label("并发数", "1 - 2048"))
                                            .child(input_box(
                                                "threads-input",
                                                &self.threads,
                                                "32",
                                                threads_focus,
                                                cx.listener(Self::on_threads_key),
                                                cx.listener(Self::paste_threads),
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_3()
                                    .child(
                                        div()
                                            .id("start-download")
                                            .h(px(42.))
                                            .px(px(22.))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .rounded_lg()
                                            .bg(rgb(0x4f7cff))
                                            .hover(|style| style.bg(rgb(0x6b8dff)).cursor_pointer())
                                            .on_click(cx.listener(Self::start_download))
                                            .child("开始下载"),
                                    )
                                    .child(
                                        div()
                                            .id("start-login")
                                            .h(px(42.))
                                            .px(px(18.))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .rounded_lg()
                                            .border_1()
                                            .border_color(rgb(0x2b4165))
                                            .text_color(rgb(0xaec4e8))
                                            .hover(|style| style.bg(rgb(0x1a2a46)).cursor_pointer())
                                            .on_click(cx.listener(Self::start_login))
                                            .child("扫码登录"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(0x7183a3))
                                            .child("登录后可下载需要 Cookie 的分享链接"),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_4()
                            .p(px(22.))
                            .rounded_xl()
                            .bg(rgb(0x131f35))
                            .border_1()
                            .border_color(rgb(0x223451))
                            .child(
                                div()
                                    .flex()
                                    .justify_between()
                                    .items_center()
                                    .child(div().text_xl().child("当前任务"))
                                    .child(
                                        div()
                                            .px(px(10.))
                                            .py(px(5.))
                                            .rounded_full()
                                            .bg(rgb(0x17243b))
                                            .text_color(state_color)
                                            .text_xs()
                                            .child(displayed_state.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .text_color(rgb(0x7183a3))
                                                    .child("输出文件"),
                                            )
                                            .child(div().text_lg().child(displayed_output)),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .items_center()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .text_color(rgb(0x7183a3))
                                                    .child("并发分片"),
                                            )
                                            .child(
                                                div()
                                                    .text_lg()
                                                    .child(format!("{} 路", snapshot.threads)),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex()
                                            .justify_between()
                                            .text_sm()
                                            .text_color(rgb(0x93a4bf))
                                            .child(format!("{percent:.1}%"))
                                            .child(format!(
                                                "{}/{}",
                                                snapshot.written, snapshot.total
                                            )),
                                    )
                                    .child(
                                        div()
                                            .h(px(10.))
                                            .w_full()
                                            .rounded_full()
                                            .bg(rgb(0x1e2a40))
                                            .child(
                                                div()
                                                    .h_full()
                                                    .w(px(progress_width))
                                                    .rounded_full()
                                                    .bg(rgb(0x34d399)),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .gap_3()
                                    .child(metric_card("已写入", format_bytes(snapshot.written)))
                                    .child(metric_card("文件大小", format_bytes(snapshot.total)))
                                    .child(metric_card("状态", snapshot.state.clone())),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .p(px(20.))
                            .rounded_xl()
                            .bg(rgb(0x101a2c))
                            .border_1()
                            .border_color(rgb(0x1c2b45))
                            .child(div().text_sm().child("飞舞的下载能力"))
                            .child(
                                div()
                                    .flex()
                                    .gap_3()
                                    .child(feature_item(
                                        "Range 分片",
                                        "多路并发拉取，提升大文件吞吐",
                                    ))
                                    .child(feature_item(
                                        "断点续传",
                                        "原子 .qmeta 账本，异常后继续任务",
                                    ))
                                    .child(feature_item(
                                        "稳定重试",
                                        "短体指数退避，应对临时网络波动",
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_between()
                            .text_xs()
                            .text_color(rgb(0x52627d))
                            .child("桌面端负责可视化任务，命令行支持无桌面 Linux")
                            .child("feiwu login · feiwu download"),
                    ),
            )
            .child(login_modal)
    }
}

fn field_label(title: &str, hint: &str) -> impl IntoElement {
    div()
        .flex()
        .justify_between()
        .items_center()
        .text_sm()
        .child(title.to_owned())
        .child(
            div()
                .text_xs()
                .text_color(rgb(0x7183a3))
                .child(hint.to_owned()),
        )
}

fn metric_card(title: &str, value: String) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .flex_1()
        .p(px(12.))
        .rounded_lg()
        .bg(rgb(0x17243b))
        .child(
            div()
                .text_xs()
                .text_color(rgb(0x7183a3))
                .child(title.to_owned()),
        )
        .child(div().text_sm().child(value))
}

fn feature_item(title: &str, body: &str) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .flex_1()
        .p(px(12.))
        .rounded_lg()
        .bg(rgb(0x17243b))
        .child(
            div()
                .text_sm()
                .text_color(rgb(0xb7c8e6))
                .child(title.to_owned()),
        )
        .child(
            div()
                .text_xs()
                .text_color(rgb(0x7183a3))
                .child(body.to_owned()),
        )
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} {}", bytes, UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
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

fn spawn_qr_login(state: Arc<Mutex<LoginSnapshot>>) {
    thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().expect("创建 Tokio runtime 失败");
        runtime.block_on(async move {
            let mut login = match QrLogin::start().await {
                Ok(login) => login,
                Err(error) => {
                    let mut state = state.lock().unwrap();
                    state.busy = false;
                    state.state = format!("获取二维码失败：{error}");
                    return;
                }
            };
            let qr = match login.render_terminal() {
                Ok(qr) => qr,
                Err(error) => {
                    let mut state = state.lock().unwrap();
                    state.busy = false;
                    state.state = format!("生成二维码失败：{error}");
                    return;
                }
            };
            {
                let mut state = state.lock().unwrap();
                state.qr = qr;
                state.scan_url = login.scan_url().to_owned();
                state.state = "请使用夸克手机客户端扫码".into();
            }

            loop {
                QrLogin::wait_poll_interval().await;
                let poll = match login.poll().await {
                    Ok(poll) => poll,
                    Err(error) => {
                        let mut state = state.lock().unwrap();
                        state.busy = false;
                        state.state = format!("轮询登录状态失败：{error}");
                        break;
                    }
                };
                match poll.state {
                    QrState::Waiting => {
                        state.lock().unwrap().state = "等待扫码…".into();
                    }
                    QrState::Scanned => {
                        state.lock().unwrap().state = "已扫描，请在手机上确认登录…".into();
                    }
                    QrState::GotTicket => {
                        let Some(ticket) = poll.ticket else {
                            let mut state = state.lock().unwrap();
                            state.busy = false;
                            state.state = "登录失败：服务端没有返回票据".into();
                            break;
                        };
                        state.lock().unwrap().state = "正在换取登录 Cookie…".into();
                        match login.exchange_cookie(&ticket).await {
                            Ok(cookie) => match save_cookie(&default_cookie_path(), &cookie) {
                                Ok(()) => {
                                    let mut state = state.lock().unwrap();
                                    state.busy = false;
                                    state.success = true;
                                    state.state = "登录成功，Cookie 已保存".into();
                                    break;
                                }
                                Err(error) => {
                                    let mut state = state.lock().unwrap();
                                    state.busy = false;
                                    state.state = format!("保存 Cookie 失败：{error}");
                                    break;
                                }
                            },
                            Err(error) => {
                                let mut state = state.lock().unwrap();
                                state.busy = false;
                                state.state = format!("换取 Cookie 失败：{error}");
                                break;
                            }
                        }
                    }
                    QrState::Invalid => {
                        let mut state = state.lock().unwrap();
                        state.busy = false;
                        state.state = "二维码已失效，请关闭后重新扫码".into();
                        break;
                    }
                    QrState::Expired => {
                        let mut state = state.lock().unwrap();
                        state.busy = false;
                        state.state = "二维码已过期，请关闭后重新扫码".into();
                        break;
                    }
                    QrState::Timeout => {
                        let mut state = state.lock().unwrap();
                        state.busy = false;
                        state.state = "扫码登录超时，请关闭后重新扫码".into();
                        break;
                    }
                }
            }
        });
    });
}

/// 启动 GPUI 窗口。带 URL 参数时会自动开始下载，否则显示可编辑表单。
pub fn run(url: Option<String>, output: Option<PathBuf>, threads: usize) {
    let output_path = output.unwrap_or_else(|| PathBuf::from("download.bin"));
    let initial_url = url.unwrap_or_default();
    let logged_in = load_cookie(&default_cookie_path())
        .ok()
        .flatten()
        .or_else(|| std::env::var("FEIWU_COOKIE").ok())
        .is_some();
    let initial = Snapshot {
        url: initial_url.clone(),
        output: output_path.display().to_string(),
        threads,
        logged_in,
        state: if initial_url.is_empty() {
            "idle".into()
        } else {
            "starting".into()
        },
        ..Snapshot::default()
    };
    let shared = Arc::new(Mutex::new(initial.clone()));
    let login_shared = Arc::new(Mutex::new(LoginSnapshot::default()));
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
        let bounds = Bounds::centered(None, size(px(1040.), px(720.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            move |_, cx| {
                let view = cx.new(|cx| {
                    DownloaderView::new(
                        Arc::clone(&shared),
                        Arc::clone(&login_shared),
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
