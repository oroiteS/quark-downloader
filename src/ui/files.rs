use super::*;
use feiwu::{batch::Selection, cloud::ShareError};

#[derive(Default)]
pub(super) struct Browser {
    source: Option<Source>,
    input: Option<(String, String)>,
    path: Vec<(String, String)>,
    items: Vec<File>,
    pending: Vec<File>,
    name_order: NameOrder,
    selection: Selection,
    busy: bool,
    error: String,
    share_unavailable: bool,
}

impl Browser {
    // 只在绘制新一帧前合并分页，避免后台加载在鼠标按下时改变可见行的含义。
    fn prepare_rows(&mut self, order: NameOrder) {
        if self.pending.is_empty() && self.name_order == order {
            return;
        }
        self.items.append(&mut self.pending);
        self.selection.sort_by_name(&mut self.items, order);
        self.name_order = order;
    }

    fn matches_inputs(&self, view: &DownloaderView, cx: &App) -> bool {
        self.input.as_ref().is_none_or(|(text, code)| {
            text.as_str() == view.url_input.read(cx).content.as_str()
                && code.as_str() == view.code_input.read(cx).content.as_str()
        })
    }

    fn load(mut self, session: Option<Arc<Session>>) -> Arc<Mutex<Self>> {
        self.busy = true;
        let directory = self
            .path
            .last()
            .map(|(id, _)| id.clone())
            .unwrap_or_else(|| "0".into());
        let source = self.source.clone();
        let input = self.input.clone();
        // 目录切换会丢弃旧结果。后台只持有弱引用，用户离开目录后无需继续翻页。
        let shared = Arc::new(Mutex::new(self));
        let result = Arc::downgrade(&shared);
        thread::spawn(move || {
            let response = tokio::runtime::Runtime::new().unwrap().block_on(async {
                let cloud = Cloud::new(session)?;
                let source = match source {
                    Some(source) => source,
                    None => {
                        let (text, code) = input.context("请重新打开链接。")?;
                        cloud.open(&text, &code).await?
                    }
                };
                result
                    .upgrade()
                    .context("已离开目录")?
                    .lock()
                    .unwrap()
                    .source = Some(source.clone());
                cloud
                    .read_directory(&source, &directory, |items| {
                        result
                            .upgrade()
                            .context("已离开目录")?
                            .lock()
                            .unwrap()
                            .pending
                            .extend(items);
                        Ok(())
                    })
                    .await
            });
            if let Some(result) = result.upgrade() {
                let mut state = result.lock().unwrap();
                state.busy = false;
                if let Err(error) = response {
                    state.share_unavailable = matches!(
                        error.downcast_ref::<ShareError>(),
                        Some(ShareError::Unavailable | ShareError::Revoked)
                    );
                    state.error = error.to_string();
                }
            }
        });
        shared
    }
}

impl DownloaderView {
    fn browser(&self) -> &Arc<Mutex<Browser>> {
        match self.home_tab {
            HomeTab::Share => &self.share,
            HomeTab::Drive => &self.drive,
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
        let session = self.login.lock().unwrap().session.clone();
        if session.is_some() {
            self.drive = Browser {
                source: Some(Source::Drive),
                ..Default::default()
            }
            .load(session);
        }
    }

    fn navigate(&mut self, change: impl FnOnce(&mut Browser), cx: &mut Context<Self>) {
        let session = self.login.lock().unwrap().session.clone();
        let mut next = {
            let current = self.browser().lock().unwrap();
            Browser {
                source: current.source.clone(),
                input: current.input.clone(),
                path: current.path.clone(),
                ..Default::default()
            }
        };
        change(&mut next);
        let next = next.load(session);
        match self.home_tab {
            HomeTab::Share => self.share = next,
            HomeTab::Drive => self.drive = next,
        }
        cx.notify();
    }

    fn open_link(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.parse_share(window, cx);
    }

    fn toggle_name_order(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.settings.name_order = self.settings.name_order.reversed();
        self.settings.save();
        cx.notify();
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
            let session = self.login.lock().unwrap().session.clone();
            self.share = Browser {
                input: Some((text, code)),
                ..Default::default()
            }
            .load(session);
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

    fn select_row(&mut self, index: usize, event: &ClickEvent, cx: &mut Context<Self>) {
        let (toggle, range, open) = match event {
            ClickEvent::Mouse(click) if click.down.button == MouseButton::Left => {
                // GPUI 按平台映射系统多选键，macOS 用 Command，Windows 和 Linux 用 Ctrl。
                let modifiers = click.down.modifiers;
                (
                    modifiers.secondary(),
                    modifiers.shift,
                    event.click_count() == 2,
                )
            }
            ClickEvent::Mouse(_) => return,
            ClickEvent::Keyboard(key) => match key.button {
                gpui::KeyboardButton::Enter => (false, false, true),
                gpui::KeyboardButton::Space => (true, false, false),
            },
        };
        let mut browser = self.browser().lock().unwrap();
        let Some(file) = browser.items.get(index) else {
            return;
        };
        if open && file.dir && !range && !toggle {
            let folder = (file.id.clone(), file.name.clone());
            drop(browser);
            self.navigate(|next| next.path.push(folder), cx);
        } else {
            browser.selection.click(index, toggle, range);
            cx.notify();
        }
    }

    fn list_key(&mut self, event: &gpui::KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let mut browser = self.browser().lock().unwrap();
        let count = browser.items.len();
        match event.keystroke.key.as_str() {
            "a" if event.keystroke.modifiers.secondary() => browser.selection.select_all(count),
            "escape" => browser.selection.clear(),
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn download_files(&mut self, all: bool, cx: &mut Context<Self>) {
        let login = self.login.lock().unwrap();
        if login.revision != self.revision || self.snapshot.lock().unwrap().active() {
            return;
        }
        let browser = self.browser().lock().unwrap();
        if !browser.matches_inputs(self, cx)
            || (all && (browser.busy || !browser.pending.is_empty() || !browser.error.is_empty()))
        {
            return;
        }
        let Some(source) = browser.source.clone() else {
            return;
        };
        let mut entries = if all {
            browser.items.clone()
        } else {
            browser
                .selection
                .selected(&browser.items)
                .cloned()
                .collect()
        };
        if entries.is_empty() {
            return;
        }
        if let Source::Direct(url) = &source {
            entries[0].name = filename_from_url(url);
        }
        let batch = DownloadBatch {
            source,
            entries,
            name_order: browser.name_order,
            output_dir: self.settings.output_dir.clone(),
            limits: self.settings.limits,
            session: login.session.clone(),
        };
        drop(browser);
        drop(login);
        self.task_scroll = gpui::UniformListScrollHandle::new();
        batch.start(self.snapshot.clone(), self.history.clone());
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
        let list = self.browser();
        let mut current = list.lock().unwrap();
        current.prepare_rows(self.settings.name_order);
        // 编辑链接或提取码后，旧列表不能再作为当前输入的下载结果。
        let blank = Browser::default();
        let browser = if current.matches_inputs(self, cx) {
            &*current
        } else {
            &blank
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
                .when(
                    (browser.source.is_some() || browser.share_unavailable) && !browser.busy,
                    |el| {
                        el.child(
                            button("replace-share", "粘贴新链接", p)
                                .on_click(cx.listener(Self::paste_link)),
                        )
                    },
                )
                .child(if browser.busy {
                    disabled("解析中…", p)
                } else {
                    let parse = if browser.items.is_empty() {
                        primary("parse-share", "解析", p)
                    } else {
                        button("parse-share", "解析", p)
                    };
                    parse
                        .on_click(cx.listener(Self::open_link))
                        .into_any_element()
                });
            view = view.child(inputs);
        }
        let signed_out = !share && login.session.is_none();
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
        if !signed_out && !browser.items.is_empty() {
            let count = browser.items.len();
            let selected = browser.selection.len();
            let status = if !browser.error.is_empty() {
                "列表未加载完，请刷新".to_owned()
            } else if browser.busy {
                format!("已加载 {count} 项…")
            } else if selected == 0 {
                format!("共 {count} 项")
            } else {
                format!("已选 {selected} 项，共 {count} 项")
            };
            toolbar = toolbar.child(
                div()
                    .flex_shrink_0()
                    .text_sm()
                    .text_color(if !browser.error.is_empty() {
                        p.danger
                    } else if selected > 0 {
                        p.accent
                    } else {
                        p.muted
                    })
                    .child(status),
            );
            if count > 1 {
                let (label, glyph) = match browser.name_order {
                    NameOrder::Ascending => ("名称升序", "sort-up"),
                    NameOrder::Descending => ("名称降序", "sort-down"),
                };
                toolbar = toolbar.child(
                    button("name-order", label, p)
                        .gap_1()
                        .child(icon(glyph, p.accent, 16.))
                        .on_click(cx.listener(Self::toggle_name_order)),
                );
            }
        }
        if browser.source.is_some() && !signed_out {
            if !browser.path.is_empty() {
                toolbar = toolbar.child(button("folder-up", "上一级", p).on_click(cx.listener(
                    |view, _, _, cx| {
                        view.navigate(
                            |next| {
                                next.path.pop();
                            },
                            cx,
                        )
                    },
                )));
            }
            if !browser.busy && !matches!(browser.source, Some(Source::Direct(_))) {
                toolbar = toolbar.child(button("drive-refresh", "刷新", p).on_click(cx.listener(
                    |view, _, _, cx| {
                        view.navigate(
                            |next| {
                                // 刷新分享凭证时保留当前目录和原提取码。
                                if matches!(next.source, Some(Source::Share { .. })) {
                                    next.source = None;
                                }
                            },
                            cx,
                        )
                    },
                )));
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
        } else if !browser.items.is_empty() {
            let palette = *p;
            let list = Arc::clone(list);
            let list_id = match browser.name_order {
                NameOrder::Ascending => "file-list-asc",
                NameOrder::Descending => "file-list-desc",
            };
            let id = (list_id, Arc::as_ptr(&list) as usize);
            div()
                .size_full()
                .on_key_down(cx.listener(Self::list_key))
                .child(
                    gpui::uniform_list(
                        id,
                        browser.items.len(),
                        cx.processor(move |_, range: Range<usize>, _, cx| {
                            let browser = list.lock().unwrap();
                            range
                                .map(|index| {
                                    file_row(
                                        index,
                                        &browser.items[index],
                                        browser.selection.contains(index),
                                        &palette,
                                        cx,
                                    )
                                })
                                .collect::<Vec<_>>()
                        }),
                    )
                    .size_full(),
                )
        } else if browser.busy {
            empty.child("正在读取文件…")
        } else if !browser.error.is_empty() {
            empty
                .child(div().text_color(p.danger).child(browser.error.clone()))
                .when(share && !browser.share_unavailable, |el| {
                    el.child(
                        button("retry-share", "重新解析", p).on_click(cx.listener(Self::open_link)),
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
        } else {
            empty.child("这个文件夹是空的")
        };
        let ready = !signed_out && !browser.items.is_empty() && !snapshot.active();
        let selected = ready && !browser.selection.is_empty();
        let all = ready && !browser.busy && browser.error.is_empty();
        let hint = if cfg!(target_os = "macos") {
            "按住 ⌘ 多选，Shift 连选，双击打开文件夹"
        } else {
            "按住 Ctrl 多选，Shift 连选，双击打开文件夹"
        };
        let footer = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap_2()
            .child(download_button(
                "download-selected",
                "下载选中",
                selected,
                false,
                p,
                cx,
            ))
            .child(download_button(
                "download-all",
                "下载全部",
                all,
                true,
                p,
                cx,
            ))
            .child(
                div()
                    .ml_2()
                    .flex_1()
                    .min_w(px(0.))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .text_xs()
                    .text_color(p.muted)
                    .when(ready, |el| el.child(div().truncate().child(hint)))
                    .when(snapshot.active(), |el| el.child("当前任务结束后可继续下载"))
                    .child(
                        div()
                            .truncate()
                            .child(format!("保存到  {}", self.output_dir)),
                    ),
            )
            .when(snapshot.active(), |el| {
                el.child(
                    button("current-task", "查看任务", p).on_click(cx.listener(Self::show_tasks)),
                )
            });

        view.child(
            div()
                .flex()
                .flex_1()
                .flex_col()
                .gap_2()
                .min_h(px(212.))
                .child(toolbar)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_h(px(0.))
                        .overflow_hidden()
                        .rounded_lg()
                        .bg(p.surface)
                        .border_1()
                        .border_color(p.border)
                        .child(body),
                ),
        )
        .child(footer)
    }
}

fn file_row(
    index: usize,
    file: &File,
    selected: bool,
    p: &Palette,
    cx: &mut Context<DownloaderView>,
) -> gpui::Stateful<gpui::Div> {
    let color = if selected { p.accent } else { p.muted };
    let detail = if file.dir {
        "文件夹".to_owned()
    } else {
        file.size.map(format_bytes).unwrap_or_default()
    };
    div()
        .id(SharedString::from(format!("file-row-{}", file.id)))
        .tab_index(0)
        .h(px(48.))
        .w_full()
        .flex()
        .items_center()
        .gap_3()
        .pr(px(16.))
        .text_sm()
        .border_1()
        .border_color(gpui::transparent_black())
        .focus(|s| s.border_color(p.outline))
        .when(selected, |el| el.bg(p.accent_soft))
        .when(!selected, |el| el.hover(|s| s.bg(p.surface_alt)))
        .child(
            div()
                .w(px(3.))
                .h(px(30.))
                .rounded_full()
                .flex_shrink_0()
                .when(selected, |el| el.bg(p.accent)),
        )
        .child(icon(if file.dir { "folder" } else { "file" }, color, 19.))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .truncate()
                .child(file.name.clone()),
        )
        .child(
            div()
                .flex_shrink_0()
                .text_color(if selected { p.text } else { p.muted })
                .child(detail),
        )
        .on_click(cx.listener(move |view, event, _, cx| view.select_row(index, event, cx)))
}

fn download_button(
    id: &'static str,
    label: &'static str,
    enabled: bool,
    all: bool,
    p: &Palette,
    cx: &mut Context<DownloaderView>,
) -> gpui::AnyElement {
    if !enabled {
        return div()
            .flex()
            .flex_shrink_0()
            .gap_2()
            .items_center()
            .justify_center()
            .h(px(40.))
            .px(px(12.))
            .rounded_md()
            .border_1()
            .border_color(p.border)
            .bg(p.surface)
            .text_sm()
            .text_color(p.muted)
            .opacity(0.6)
            .cursor(CursorStyle::OperationNotAllowed)
            .child(icon("download", p.muted, 17.))
            .child(label)
            .into_any_element();
    }
    let (action, color) = if all {
        (button(id, label, p), p.text)
    } else {
        (primary(id, label, p), p.accent_text)
    };
    action
        .flex_row_reverse()
        .child(icon("download", color, 17.))
        .on_click(cx.listener(move |view, _, _, cx| view.download_files(all, cx)))
        .into_any_element()
}
