use super::*;
use feiwu::cloud::{Cloud, File, PAGE_SIZE, Source};

#[derive(Default, Clone)]
pub(super) struct Browser {
    source: Option<Source>,
    input: Option<(String, String)>,
    path: Vec<(String, String)>,
    page: usize,
    items: Vec<File>,
    busy: bool,
    error: String,
}

impl Browser {
    fn load(
        mut self,
        cookie: Option<Arc<str>>,
        link: Option<(String, String)>,
    ) -> Arc<Mutex<Self>> {
        if link.is_some() {
            self.input = link.clone();
        }
        self.busy = true;
        self.error.clear();
        self.items.clear();
        self.page = self.page.max(1);
        let page = self.page;
        let directory = self
            .path
            .last()
            .map(|(id, _)| id.clone())
            .unwrap_or_else(|| "0".into());
        let source = self.source.clone();
        // 每次打开目录都换一份结果，较早的请求返回时不会覆盖当前列表。
        let shared = Arc::new(Mutex::new(self));
        let result = shared.clone();
        thread::spawn(move || {
            let response = tokio::runtime::Runtime::new().unwrap().block_on(async {
                let cloud = Cloud::new(cookie.as_deref())?;
                let source = match link {
                    Some((text, code)) => cloud.open(&text, &code).await?,
                    None => source.context("请重新打开链接。")?,
                };
                let items = cloud.list(&source, &directory, page).await?;
                Ok::<_, anyhow::Error>((source, items))
            });
            let mut state = result.lock().unwrap();
            state.busy = false;
            match response {
                Ok((source, items)) => {
                    state.source = Some(source);
                    state.items = items;
                }
                Err(error) => state.error = error.to_string(),
            }
        });
        shared
    }
}

impl DownloaderView {
    fn browser(&mut self) -> &mut Arc<Mutex<Browser>> {
        match self.home_tab {
            HomeTab::Share => &mut self.share,
            HomeTab::Drive => &mut self.drive,
        }
    }

    pub(super) fn select_drive_tab(
        &mut self,
        _: &ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.home_tab = HomeTab::Drive;
        if self.drive.lock().unwrap().source.is_none() {
            self.load_drive();
        }
        cx.notify();
    }

    pub(super) fn load_drive(&mut self) {
        let cookie = self.login.lock().unwrap().cookie.clone();
        if cookie.is_some() {
            self.drive = Browser {
                source: Some(Source::Drive),
                ..Default::default()
            }
            .load(cookie, None);
        }
    }

    fn navigate(&mut self, change: impl FnOnce(&mut Browser), cx: &mut Context<Self>) {
        let cookie = self.login.lock().unwrap().cookie.clone();
        let mut browser = self.browser().lock().unwrap().clone();
        if browser.busy {
            return;
        }
        change(&mut browser);
        *self.browser() = browser.load(cookie, None);
        cx.notify();
    }

    fn open_link(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.parse_share(window, cx);
    }

    pub(super) fn parse_share(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.url_input.read(cx).content_string();
        let code = self.code_input.read(cx).content_string();
        {
            let current = self.share.lock().unwrap();
            if current.busy
                && current
                    .input
                    .as_ref()
                    .is_some_and(|(old, pass)| old == &text && pass == &code)
            {
                return;
            }
        }
        if text.trim().is_empty() {
            self.url_input.read(cx).focus_handle.focus(window);
            self.share = Arc::new(Mutex::new(Browser {
                error: "请先粘贴一个分享链接。".into(),
                ..Default::default()
            }));
        } else {
            let cookie = self.login.lock().unwrap().cookie.clone();
            self.share = Browser::default().load(cookie, Some((text, code)));
        }
        cx.notify();
    }

    fn paste_link(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .filter(|s| !s.trim().is_empty())
        {
            self.url_input.update(cx, |input, cx| {
                input.set_content(text.replace(['\r', '\n'], " "));
                cx.notify();
            });
            self.code_input.update(cx, |input, cx| {
                input.set_content("");
                cx.notify();
            });
            self.parse_share(window, cx);
        } else {
            self.share = Arc::new(Mutex::new(Browser {
                error: "剪贴板里没有链接，请先复制分享链接。".into(),
                ..Default::default()
            }));
            cx.notify();
        }
    }

    fn choose_file(&mut self, index: usize, cx: &mut Context<Self>) {
        let browser = self.browser().lock().unwrap().clone();
        let (Some(source), Some(file)) = (browser.source, browser.items.get(index)) else {
            return;
        };
        if file.dir {
            self.navigate(
                |b| {
                    b.page = 1;
                    b.path.push((file.id.clone(), file.name.clone()));
                },
                cx,
            );
            return;
        }
        if self.snapshot.lock().unwrap().active() {
            self.page = Page::Tasks;
            cx.notify();
            return;
        }
        let name = match &source {
            Source::Direct(url) => filename_from_url(url),
            _ => file
                .name
                .replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|'], "_"),
        };
        let name = name.trim_end_matches([' ', '.']);
        let name = if name.is_empty() {
            "夸克下载文件"
        } else {
            name
        };
        let output = available_path(&self.settings.output_dir, name);
        let mut snapshot = self.snapshot.lock().unwrap();
        snapshot.output_dir = self.settings.output_dir.display().to_string();
        snapshot.output_file = output.display().to_string();
        snapshot.threads = self.settings.threads;
        snapshot.written = 0;
        snapshot.total = file.size.unwrap_or(0);
        snapshot.state = "准备下载".into();
        snapshot.logs.push(format!("准备下载：{name}"));
        self.pause_flag.store(false, Ordering::Relaxed);
        let cookie = self.login.lock().unwrap().cookie.clone();
        spawn_download(
            self.snapshot.clone(),
            self.history.clone(),
            self.pause_flag.clone(),
            DownloadSource::Cloud(source, file.clone()),
            output,
            self.settings.threads,
            cookie,
        );
        drop(snapshot);
        self.page = Page::Tasks;
        cx.notify();
    }

    pub(super) fn render_home(
        &self,
        login: &LoginSnapshot,
        snapshot: &Snapshot,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let share = self.home_tab == HomeTab::Share;
        let list = if share { &self.share } else { &self.drive };
        let current = list.lock().unwrap();
        // 编辑链接或提取码后，旧列表不能再作为当前输入的下载结果。
        let blank = Browser::default();
        let browser = if current.input.as_ref().is_some_and(|(text, code)| {
            text.as_str() != self.url_input.read(cx).content.as_str()
                || code.as_str() != self.code_input.read(cx).content.as_str()
        }) {
            &blank
        } else {
            &*current
        };
        let tab = |id: &'static str, glyph: &'static str, label: &'static str, selected: bool| {
            let color = if selected { p.accent } else { p.muted };
            control(id, p)
                .text_color(color)
                .when(selected, |el| el.bg(p.accent_soft))
                .child(icon(glyph, color, 18.))
                .child(label)
        };
        let tabs = div()
            .flex()
            .gap_1()
            .child(
                tab("home-share-tab", "link", "分享链接", share)
                    .on_click(cx.listener(Self::select_share_tab)),
            )
            .child(
                tab("home-drive-tab", "drive", "我的网盘", !share)
                    .on_click(cx.listener(Self::select_drive_tab)),
            );
        let mut view = div()
            .flex()
            .flex_col()
            .gap_5()
            .p(px(32.))
            .h_full()
            .min_h(px(580.))
            .child(heading("下载"))
            .child(tabs);
        if share {
            let inputs = div()
                .flex()
                .items_end()
                .gap_2()
                .child(
                    div()
                        .min_w(px(0.))
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(field_label("分享链接或文件直链", p))
                        .child(self.url_input.clone()),
                )
                .child(
                    div()
                        .w(px(116.))
                        .flex_shrink_0()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(field_label("提取码", p))
                        .child(self.code_input.clone()),
                )
                .when(browser.source.is_some() && !browser.busy, |el| {
                    el.child(
                        button("replace-share", "粘贴新链接", p)
                            .on_click(cx.listener(Self::paste_link)),
                    )
                })
                .child(if browser.busy {
                    disabled("解析中…", p)
                } else {
                    primary("parse-share", "解析", p)
                        .on_click(cx.listener(Self::open_link))
                        .into_any_element()
                });
            view = view.child(inputs);
        }
        let signed_out = !share && login.cookie.is_none();
        let title = browser
            .path
            .last()
            .map(|(_, name)| name.as_str())
            .unwrap_or(if share {
                "分享文件"
            } else {
                "我的网盘"
            });
        let mut toolbar = div()
            .flex()
            .items_center()
            .gap_2()
            .h(px(40.))
            .child(icon("folder", p.muted, 18.))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .text_sm()
                    .child(title.to_owned()),
            );
        if !browser.busy && browser.source.is_some() && !signed_out {
            if !browser.path.is_empty() {
                toolbar = toolbar.child(button("folder-up", "上一级", p).on_click(cx.listener(
                    |view, _, _, cx| {
                        view.navigate(
                            |b| {
                                b.path.pop();
                                b.page = 1;
                            },
                            cx,
                        )
                    },
                )));
            }
            if browser.page > 1 {
                toolbar = toolbar
                    .child(button("previous-page", "上一页", p).on_click(
                        cx.listener(|view, _, _, cx| view.navigate(|b| b.page -= 1, cx)),
                    ));
            }
            if browser.items.len() == PAGE_SIZE {
                toolbar = toolbar
                    .child(button("next-page", "下一页", p).on_click(
                        cx.listener(|view, _, _, cx| view.navigate(|b| b.page += 1, cx)),
                    ));
            }
            if !matches!(browser.source, Some(Source::Direct(_))) {
                toolbar = toolbar.child(
                    button("drive-refresh", "刷新", p)
                        .on_click(cx.listener(|view, _, _, cx| view.navigate(|_| {}, cx))),
                );
            }
        }
        let empty = div()
            .flex()
            .flex_1()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .min_h(px(158.))
            .text_color(p.muted)
            .text_sm();
        let body = if signed_out {
            empty
                .child(icon("drive", p.muted, 44.))
                .child("登录后即可查看网盘文件。")
                .child(
                    primary("drive-login", "前往登录", p).on_click(cx.listener(Self::show_login)),
                )
        } else if browser.busy {
            empty.child("正在读取文件…")
        } else if !browser.error.is_empty() {
            empty
                .child(div().text_color(p.danger).child(browser.error.clone()))
                .when(share, |el| {
                    el.child(
                        button("paste-share", "重新粘贴并解析", p)
                            .on_click(cx.listener(Self::paste_link)),
                    )
                })
        } else if share && browser.source.is_none() {
            empty
                .child(icon("link", p.muted, 42.))
                .child(
                    div()
                        .text_base()
                        .text_color(p.text)
                        .child("复制夸克链接，查看可下载的文件"),
                )
                .child(
                    button("paste-share", "粘贴并解析", p).on_click(cx.listener(Self::paste_link)),
                )
        } else if browser.items.is_empty() {
            empty.child(if browser.page > 1 {
                "已经没有更多文件了"
            } else {
                "这个文件夹是空的"
            })
        } else {
            div()
                .flex()
                .flex_col()
                .flex_shrink_0()
                .children(browser.items.iter().enumerate().map(|(i, file)| {
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .px(px(12.))
                        .h(px(56.))
                        .flex_shrink_0()
                        .border_b_1()
                        .border_color(p.border)
                        .child(icon(if file.dir { "folder" } else { "file" }, p.muted, 20.))
                        .child(
                            div()
                                .text_sm()
                                .flex_1()
                                .min_w(px(0.))
                                .truncate()
                                .child(file.name.clone()),
                        )
                        .child(div().text_sm().text_color(p.muted).child(if file.dir {
                            "文件夹".into()
                        } else {
                            file.size.map(format_bytes).unwrap_or_default()
                        }))
                        .child(
                            control(("file-action", i), p)
                                .text_color(p.accent)
                                .child(if file.dir {
                                    "打开"
                                } else if snapshot.active() {
                                    "查看当前任务"
                                } else {
                                    "下载"
                                })
                                .on_click(
                                    cx.listener(move |view, _, _, cx| view.choose_file(i, cx)),
                                ),
                        )
                }))
        };
        view.child(
            div()
                .flex()
                .flex_1()
                .flex_col()
                .gap_2()
                .min_h(px(228.))
                .child(toolbar)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_h(px(0.))
                        .id(if share { "share-files" } else { "drive-files" })
                        .overflow_y_scroll()
                        .rounded_lg()
                        .bg(p.surface)
                        .border_1()
                        .border_color(p.border)
                        .child(body),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .text_sm()
                .text_color(p.muted)
                .child("保存到")
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .child(self.output_dir.clone()),
                ),
        )
    }
}

fn available_path(dir: &Path, name: &str) -> PathBuf {
    let original = dir.join(name);
    let stem = original.file_stem().unwrap_or_default().to_string_lossy();
    let suffix = original
        .extension()
        .map(|ext| format!(".{}", ext.to_string_lossy()))
        .unwrap_or_default();
    let mut candidate = original.clone();
    let mut n = 1;
    while candidate.exists() && !PathBuf::from(format!("{}.qmeta", candidate.display())).is_file() {
        candidate = dir.join(format!("{stem} ({n}){suffix}"));
        n += 1;
    }
    candidate
}
