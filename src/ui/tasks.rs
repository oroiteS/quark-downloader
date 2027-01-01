use super::*;

impl DownloaderView {
    fn copy_logs(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let text = self.snapshot.lock().unwrap().logs.text();
        if !text.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            self.logs_copied_at = Some(Instant::now());
            cx.notify();
        }
    }

    fn clear_logs(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.snapshot.lock().unwrap().logs.clear();
        self.logs_copied_at = None;
        cx.notify();
    }

    fn select_task_row(&mut self, id: u64, event: &ClickEvent, cx: &mut Context<Self>) {
        self.task_menu = None;
        let (toggle, range) = match event {
            ClickEvent::Mouse(click) if click.down.button == MouseButton::Left => {
                (click.down.modifiers.secondary(), click.down.modifiers.shift)
            }
            ClickEvent::Mouse(_) => return,
            ClickEvent::Keyboard(key) => match key.button {
                gpui::KeyboardButton::Space => (true, false),
                gpui::KeyboardButton::Enter => (false, false),
            },
        };
        let ids: Vec<u64> = self
            .snapshot
            .lock()
            .unwrap()
            .tasks
            .iter()
            .map(|task| task.id)
            .collect();
        if range
            && let Some(anchor) = self.task_anchor
            && let Some(start) = ids.iter().position(|&item| item == anchor)
            && let Some(end) = ids.iter().position(|&item| item == id)
        {
            if !toggle {
                self.selected_tasks.clear();
            }
            for &item in &ids[start.min(end)..=start.max(end)] {
                self.selected_tasks.insert(item);
            }
        } else if toggle {
            if !self.selected_tasks.insert(id) {
                self.selected_tasks.remove(&id);
            }
            self.task_anchor = (!self.selected_tasks.is_empty()).then_some(id);
        } else {
            self.selected_tasks.clear();
            self.selected_tasks.insert(id);
            self.task_anchor = Some(id);
        }
        cx.notify();
    }

    fn open_task_menu_for(&mut self, id: u64, position: Point<Pixels>, cx: &mut Context<Self>) {
        if !self.selected_tasks.contains(&id) {
            self.selected_tasks.clear();
            self.selected_tasks.insert(id);
            self.task_anchor = Some(id);
        }
        let targets: Vec<u64> = self
            .snapshot
            .lock()
            .unwrap()
            .tasks
            .iter()
            .filter(|task| self.selected_tasks.contains(&task.id))
            .map(|task| task.id)
            .collect();
        if targets.is_empty() {
            self.task_menu = None;
        } else {
            self.task_menu = Some(TaskContextMenu { position, targets });
        }
        cx.notify();
    }

    fn pause_selected_tasks(&mut self, ids: Vec<u64>, cx: &mut Context<Self>) {
        self.task_menu = None;
        self.snapshot.lock().unwrap().pause_tasks(&ids);
        cx.notify();
    }

    fn resume_selected_tasks(&mut self, ids: Vec<u64>, cx: &mut Context<Self>) {
        self.task_menu = None;
        self.snapshot.lock().unwrap().resume_tasks(&ids);
        cx.notify();
    }

    fn cancel_selected_tasks(&mut self, ids: Vec<u64>, cx: &mut Context<Self>) {
        self.task_menu = None;
        self.snapshot.lock().unwrap().cancel_tasks(&ids);
        cx.notify();
    }

    fn play_selected_task(&mut self, ids: Vec<u64>, cx: &mut Context<Self>) {
        self.task_menu = None;
        let mut snapshot = self.snapshot.lock().unwrap();
        if let Some(task) = snapshot
            .tasks
            .iter()
            .find(|task| ids.contains(&task.id) && task.can_play())
        {
            let path = task.output.clone();
            let name = task.name.clone();
            open_path(&path);
            snapshot
                .logs
                .push(Level::Info, format!("打开文件：「{name}」"));
        }
        cx.notify();
    }

    fn locate_selected_task(&mut self, ids: Vec<u64>, cx: &mut Context<Self>) {
        self.task_menu = None;
        let mut snapshot = self.snapshot.lock().unwrap();
        if let Some(task) = snapshot
            .tasks
            .iter()
            .find(|task| ids.contains(&task.id) && !task.output.as_os_str().is_empty())
        {
            let path = task.output.clone();
            let name = task.name.clone();
            reveal_path(&path);
            snapshot
                .logs
                .push(Level::Info, format!("定位文件：「{name}」"));
        }
        cx.notify();
    }

    fn request_delete_local_tasks(&mut self, ids: Vec<u64>, cx: &mut Context<Self>) {
        self.task_menu = None;
        self.confirm_clear = false;
        self.confirm_delete_tasks = ids;
        cx.notify();
    }

    fn confirm_delete_local_tasks(
        &mut self,
        _: &ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ids = std::mem::take(&mut self.confirm_delete_tasks);
        for id in &ids {
            self.selected_tasks.remove(id);
        }
        self.snapshot.lock().unwrap().delete_local_tasks(&ids);
        cx.notify();
    }

    fn remove_selected_task_records(&mut self, ids: Vec<u64>, cx: &mut Context<Self>) {
        self.task_menu = None;
        for id in &ids {
            self.selected_tasks.remove(id);
        }
        self.snapshot.lock().unwrap().remove_task_records(&ids);
        cx.notify();
    }

    fn task_commands(&self, snapshot: &Snapshot, p: &Palette, cx: &mut Context<Self>) -> gpui::Div {
        let mut commands = div().flex().flex_wrap().items_center().gap_2();
        if snapshot.has_pausable() {
            commands = commands.child(
                button("pause-download", "暂停全部", p).on_click(cx.listener(Self::pause_download)),
            );
        }
        if snapshot.has_resumable() {
            commands = commands.child(
                primary("resume-download", "继续全部", p)
                    .on_click(cx.listener(Self::resume_download)),
            );
        }
        let has_completed = snapshot.completed() > 0 || !self.history.lock().unwrap().is_empty();
        if has_completed {
            commands =
                if self.confirm_clear {
                    commands
                        .child(button("cancel-clear", "取消", p).on_click(cx.listener(
                            |view, _, _, cx| {
                                view.confirm_clear = false;
                                cx.notify();
                            },
                        )))
                        .child(
                            button("confirm-clear", "确认清空记录", p)
                                .text_color(p.danger)
                                .on_click(cx.listener(Self::clear_completed)),
                        )
                } else {
                    commands.child(button("clear-completed", "清空已完成", p).on_click(
                        cx.listener(|view, _, _, cx| {
                            view.confirm_clear = true;
                            view.confirm_delete_tasks.clear();
                            cx.notify();
                        }),
                    ))
                };
        }
        commands
            .child(button("task-history", "下载记录", p).on_click(cx.listener(Self::show_history)))
            .child(
                button("open-download-dir", "打开下载目录", p)
                    .on_click(cx.listener(Self::open_download_dir)),
            )
    }

    pub(super) fn render_tasks(
        &mut self,
        snapshot: &Arc<Snapshot>,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        self.selected_tasks
            .retain(|id| snapshot.tasks.iter().any(|task| task.id == *id));
        if self
            .task_anchor
            .is_some_and(|anchor| !snapshot.tasks.iter().any(|task| task.id == anchor))
        {
            self.task_anchor = None;
        }
        self.confirm_delete_tasks
            .retain(|id| snapshot.tasks.iter().any(|task| task.id == *id));

        let status_color = phase_color(snapshot.phase, p);
        let content = if snapshot.tasks.is_empty()
            && matches!(snapshot.phase, Phase::Idle | Phase::Empty)
        {
            div()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_3()
                .flex_1()
                .min_h(px(0.))
                .rounded_xl()
                .bg(p.surface)
                .border_1()
                .border_color(p.border)
                .child(icon("download", p.muted, 42.))
                .child(div().text_color(status_color).child(snapshot.phase.label()))
                .child(primary("task-home", "选择文件", p).on_click(cx.listener(Self::show_home)))
        } else {
            let mut area = div().flex().flex_col().flex_1().min_h(px(0.)).gap_3();
            if snapshot.phase == Phase::Planning || snapshot.tasks.is_empty() {
                area = area.child(render_batch_summary(snapshot, status_color, p));
            } else {
                area = area.child(render_batch_strip(snapshot, status_color, p).flex_shrink_0());
                // 同一帧的计数和行都来自同一份快照。仅构建视口附近的任务。
                let frame = Arc::clone(snapshot);
                let palette = *p;
                let rows = gpui::uniform_list(
                    "download-task-rows",
                    frame.tasks.len(),
                    cx.processor(move |view, range: Range<usize>, _, cx| {
                        frame.tasks[range]
                            .iter()
                            .map(|task| {
                                let selected = view.selected_tasks.contains(&task.id);
                                div()
                                    .w_full()
                                    .h(px(90.))
                                    .child(view.render_task_row(task, selected, &palette, cx))
                            })
                            .collect::<Vec<_>>()
                    }),
                )
                .track_scroll(self.task_scroll.clone())
                .size_full();
                area = area.child(div().flex_1().min_h(px(0.)).overflow_hidden().child(rows));
            }
            area
        };

        let delete_banner = (!self.confirm_delete_tasks.is_empty()).then(|| {
            let targets: Vec<&TaskEntry> = snapshot
                .tasks
                .iter()
                .filter(|task| self.confirm_delete_tasks.contains(&task.id))
                .collect();
            let summary = if targets.len() == 1 {
                format!(
                    "确定删除「{}」的本地文件吗？正在下载的任务会先取消，本地进度与续传信息将一并清理，不可撤销。",
                    targets[0].name
                )
            } else {
                format!(
                    "确定删除选中的 {} 个任务的本地文件吗？正在下载的任务会先取消，本地进度与续传信息将一并清理，不可撤销。",
                    targets.len()
                )
            };
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_3()
                .p(px(14.))
                .rounded_lg()
                .bg(p.surface)
                .border_1()
                .border_color(p.danger)
                .child(
                    div()
                        .flex_1()
                        .min_w(px(220.))
                        .text_sm()
                        .text_color(p.text)
                        .child(summary),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(button("cancel-delete-local", "取消", p).on_click(cx.listener(
                            |view, _, _, cx| {
                                view.confirm_delete_tasks.clear();
                                cx.notify();
                            },
                        )))
                        .child(
                            button("confirm-delete-local", "确认删除本地文件", p)
                                .text_color(p.danger)
                                .border_color(p.danger)
                                .on_click(cx.listener(Self::confirm_delete_local_tasks)),
                        ),
                )
        });

        // 日志尾部自动跟随，向上翻阅时由 ListState 保留当前可见行。
        let seq = snapshot.logs.seq();
        if seq != self.seen_logs {
            let old = self.log_scroll.item_count();
            let count = snapshot.logs.lines().len();
            let added = seq.wrapping_sub(self.seen_logs) as usize;
            if added >= count || old + added < count {
                self.log_scroll.reset(count);
            } else {
                let retained = count - added;
                if old > retained {
                    self.log_scroll.splice(0..old - retained, 0);
                }
                self.log_scroll.splice(retained..retained, added);
            }
            self.seen_logs = seq;
        }

        div()
            .flex()
            .flex_col()
            .size_full()
            .min_h(px(0.))
            .overflow_hidden()
            .gap_3()
            .px(px(24.))
            .py(px(20.))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .flex_shrink_0()
                    .gap_2()
                    .child(heading("任务"))
                    .child(self.task_commands(snapshot, p, cx)),
            )
            .when(self.confirm_clear, |el| {
                el.child(
                    div()
                        .text_color(p.muted)
                        .text_sm()
                        .child("清空后，已下载的文件仍会保留在电脑上。"),
                )
            })
            .when_some(delete_banner, |el, banner| el.child(banner))
            .child(content)
            .child(self.render_logs(snapshot, p, cx))
    }

    fn render_task_row(
        &self,
        task: &TaskEntry,
        selected: bool,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let id = task.id;
        let dot_color = task_status_color(task.status, p);
        let fraction = task.progress().map(|f| f.clamp(0.0, 1.0) as f32);
        let bar_color = match task.status {
            TaskStatus::Completed => p.success,
            TaskStatus::Failed => p.danger,
            TaskStatus::Downloading => p.accent,
            _ => p.outline,
        };
        let speed = task.speed();
        let bytes_text = match task.total {
            Some(total) => format!("{} / {}", format_bytes(task.written), format_bytes(total)),
            None if task.written > 0 => format_bytes(task.written),
            None => "0 B".to_owned(),
        };
        let percent_text = fraction
            .map(|f| format!("{:.1}%", f * 100.0))
            .unwrap_or_else(|| "0.0%".to_owned());

        let mut actions = div().flex().items_center().gap_2().flex_shrink_0().child(
            div()
                .text_xs()
                .text_color(dot_color)
                .child(task.status.label()),
        );

        if task.can_pause() {
            actions = actions.child(
                control(("task-pause-btn", id), p)
                    .h(px(28.))
                    .px(px(7.))
                    .child(icon("pause", p.muted, 14.))
                    .on_click(cx.listener(move |view, _, _, cx| {
                        cx.stop_propagation();
                        view.pause_selected_tasks(vec![id], cx);
                    })),
            );
        } else if task.can_resume() {
            actions = actions.child(
                control(("task-resume-btn", id), p)
                    .h(px(28.))
                    .px(px(7.))
                    .child(icon("play", p.accent, 14.))
                    .on_click(cx.listener(move |view, _, _, cx| {
                        cx.stop_propagation();
                        view.resume_selected_tasks(vec![id], cx);
                    })),
            );
        }

        actions = actions
            .child(
                control(("task-locate-btn", id), p)
                    .h(px(28.))
                    .px(px(8.))
                    .text_xs()
                    .text_color(p.muted)
                    .child("定位")
                    .on_click(cx.listener(move |view, _, _, cx| {
                        cx.stop_propagation();
                        view.locate_selected_task(vec![id], cx);
                    })),
            )
            .child(
                control(("task-more-btn", id), p)
                    .h(px(28.))
                    .px(px(7.))
                    .child(icon("more", p.muted, 15.))
                    .on_click(cx.listener(move |view, event: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        view.open_task_menu_for(id, event.position(), cx);
                    })),
            );

        div()
            .id(("task-row", id))
            .tab_index(0)
            .w_full()
            .flex()
            .flex_col()
            .h(px(82.))
            .justify_center()
            .gap(px(3.))
            .line_height(px(18.))
            .px(px(16.))
            .py(px(5.))
            .rounded_lg()
            .bg(if selected { p.surface_alt } else { p.surface })
            .border_1()
            .border_color(if selected { p.accent } else { p.border })
            .when(!selected, |el| el.hover(|s| s.border_color(p.outline)))
            .on_click(cx.listener(move |view, event: &ClickEvent, _, cx| {
                view.select_task_row(id, event, cx);
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |view, event: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    view.open_task_menu_for(id, event.position, cx);
                }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .size(px(8.))
                            .rounded_full()
                            .flex_shrink_0()
                            .bg(dot_color),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .text_sm()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(task.name.clone()),
                    )
                    .child(actions),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .h(px(6.))
                            .rounded_full()
                            .bg(if selected { p.surface } else { p.surface_alt })
                            .child(
                                div()
                                    .h_full()
                                    .w(relative(fraction.unwrap_or(0.0)))
                                    .rounded_full()
                                    .bg(bar_color),
                            ),
                    )
                    .when(speed > 0, |el| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(p.accent)
                                .child(format!("{}/s", format_bytes(speed))),
                        )
                    })
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(p.muted)
                            .child(bytes_text),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .w(px(44.))
                            .text_xs()
                            .text_color(p.muted)
                            .child(percent_text),
                    ),
            )
            .when_some(task.error.as_ref(), |el, error| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(p.danger)
                        .truncate()
                        .child(error.clone()),
                )
            })
    }

    pub(super) fn render_task_menu(
        &self,
        menu: &TaskContextMenu,
        snapshot: &Snapshot,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let targets: Vec<&TaskEntry> = snapshot
            .tasks
            .iter()
            .filter(|task| menu.targets.contains(&task.id))
            .collect();
        let ids: Vec<u64> = targets.iter().map(|task| task.id).collect();
        let can_pause = targets.iter().any(|task| task.can_pause());
        let can_resume = targets.iter().any(|task| task.can_resume());
        let can_cancel = targets.iter().any(|task| task.can_cancel());
        let can_play = targets.iter().any(|task| task.can_play());
        let can_locate = targets
            .iter()
            .any(|task| !task.output.as_os_str().is_empty());
        let has_targets = !ids.is_empty();

        let locate_label = if cfg!(target_os = "macos") {
            "在访达中定位"
        } else if cfg!(target_os = "windows") {
            "在资源管理器中定位"
        } else {
            "在文件管理器中定位"
        };

        let pause_ids = ids.clone();
        let resume_ids = ids.clone();
        let cancel_ids = ids.clone();
        let play_ids = ids.clone();
        let locate_ids = ids.clone();
        let delete_ids = ids.clone();
        let remove_ids = ids;

        deferred(
            anchored()
                .position(menu.position)
                .snap_to_window_with_margin(px(8.))
                .child(
                    div()
                        .id("task-context-menu")
                        .occlude()
                        .w(px(210.))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .p(px(6.))
                        .rounded_lg()
                        .bg(p.surface)
                        .border_1()
                        .border_color(p.border)
                        .shadow_lg()
                        .on_mouse_down_out(cx.listener(|view, _, _, cx| {
                            view.task_menu = None;
                            cx.notify();
                        }))
                        .child(task_menu_item(
                            "ctx-pause",
                            "暂停",
                            can_pause,
                            false,
                            p,
                            cx.listener(move |view, _, _, cx| {
                                view.pause_selected_tasks(pause_ids.clone(), cx);
                            }),
                        ))
                        .child(task_menu_item(
                            "ctx-resume",
                            "恢复",
                            can_resume,
                            false,
                            p,
                            cx.listener(move |view, _, _, cx| {
                                view.resume_selected_tasks(resume_ids.clone(), cx);
                            }),
                        ))
                        .child(task_menu_item(
                            "ctx-cancel",
                            "取消",
                            can_cancel,
                            false,
                            p,
                            cx.listener(move |view, _, _, cx| {
                                view.cancel_selected_tasks(cancel_ids.clone(), cx);
                            }),
                        ))
                        .child(div().h(px(1.)).w_full().my(px(2.)).bg(p.border))
                        .child(task_menu_item(
                            "ctx-play",
                            "播放文件",
                            can_play,
                            false,
                            p,
                            cx.listener(move |view, _, _, cx| {
                                view.play_selected_task(play_ids.clone(), cx);
                            }),
                        ))
                        .child(task_menu_item(
                            "ctx-locate",
                            locate_label,
                            can_locate,
                            false,
                            p,
                            cx.listener(move |view, _, _, cx| {
                                view.locate_selected_task(locate_ids.clone(), cx);
                            }),
                        ))
                        .child(div().h(px(1.)).w_full().my(px(2.)).bg(p.border))
                        .child(task_menu_item(
                            "ctx-delete-local",
                            "删除本地文件...",
                            has_targets,
                            true,
                            p,
                            cx.listener(move |view, _, _, cx| {
                                view.request_delete_local_tasks(delete_ids.clone(), cx);
                            }),
                        ))
                        .child(task_menu_item(
                            "ctx-remove-record",
                            "仅移除记录",
                            has_targets,
                            false,
                            p,
                            cx.listener(move |view, _, _, cx| {
                                view.remove_selected_task_records(remove_ids.clone(), cx);
                            }),
                        )),
                ),
        )
    }

    fn render_logs(&self, snapshot: &Snapshot, p: &Palette, cx: &mut Context<Self>) -> gpui::Div {
        let limits = if snapshot.active() {
            snapshot.limits
        } else {
            self.settings.limits
        };
        let copied = self
            .logs_copied_at
            .is_some_and(|at| at.elapsed() < Duration::from_secs(2));
        let header = div()
            .flex()
            .flex_shrink_0()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("运行日志"),
                    )
                    .child(div().text_xs().text_color(p.muted).child(format!(
                        "单文件最多 {} 路，同时最多 {} 个任务",
                        limits.connections, limits.concurrent_tasks
                    ))),
            )
            .when(!snapshot.logs.is_empty(), |el| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            button("copy-logs", if copied { "已复制" } else { "复制日志" }, p)
                                .h(px(30.))
                                .px(px(10.))
                                .text_xs()
                                .when(copied, |btn| btn.text_color(p.success))
                                .on_click(cx.listener(Self::copy_logs)),
                        )
                        .child(
                            button("clear-logs", "清空日志", p)
                                .h(px(30.))
                                .px(px(10.))
                                .text_xs()
                                .on_click(cx.listener(Self::clear_logs)),
                        ),
                )
            });

        let body = div()
            .flex_1()
            .min_h(px(0.))
            .w_full()
            .overflow_hidden()
            .rounded_lg()
            .bg(p.sidebar)
            .border_1()
            .border_color(p.border);
        let body = if snapshot.logs.is_empty() {
            body.flex()
                .items_center()
                .justify_center()
                .px(px(16.))
                .text_xs()
                .text_color(p.muted)
                .child("开始下载后，这里会显示进度、重试和错误日志。")
        } else {
            let logs = snapshot.logs.clone();
            let palette = *p;
            body.child(
                gpui::list(self.log_scroll.clone(), move |index, _, _| {
                    let line = &logs.lines()[index];
                    let color = match line.level {
                        Level::Error => palette.danger,
                        Level::Warn => palette.accent,
                        Level::Info => palette.text,
                        Level::Debug => palette.muted,
                    };
                    div()
                        .w_full()
                        .px(px(12.))
                        .py(px(2.))
                        .text_xs()
                        .line_height(px(18.))
                        .text_color(color)
                        .child(line.text.to_string())
                        .into_any_element()
                })
                .size_full()
                .py(px(6.)),
            )
        };

        div()
            .flex()
            .flex_col()
            .gap_2()
            .h(relative(0.33))
            .min_h(px(120.))
            .max_h(px(360.))
            .flex_shrink_0()
            .child(header)
            .child(body)
    }
}

fn task_menu_item(
    id: &'static str,
    label: &'static str,
    enabled: bool,
    danger: bool,
    p: &Palette,
    handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::AnyElement {
    if !enabled {
        return div()
            .h(px(34.))
            .w_full()
            .px(px(12.))
            .flex()
            .items_center()
            .rounded_md()
            .text_sm()
            .text_color(p.muted)
            .opacity(0.45)
            .cursor(CursorStyle::OperationNotAllowed)
            .child(label)
            .into_any_element();
    }
    control(id, p)
        .h(px(34.))
        .w_full()
        .text_color(if danger { p.danger } else { p.text })
        .child(label)
        .on_click(handler)
        .into_any_element()
}

fn phase_color(phase: Phase, p: &Palette) -> gpui::Rgba {
    match phase {
        Phase::Failed => p.danger,
        Phase::Completed => p.success,
        Phase::Paused | Phase::Partial => p.accent,
        Phase::Idle | Phase::Planning | Phase::Running | Phase::Cancelled | Phase::Empty => p.text,
    }
}

fn task_status_color(status: TaskStatus, p: &Palette) -> gpui::Rgba {
    match status {
        TaskStatus::Downloading => p.accent,
        TaskStatus::Completed => p.success,
        TaskStatus::Failed => p.danger,
        TaskStatus::Paused => p.accent,
        TaskStatus::Queued | TaskStatus::Cancelling | TaskStatus::Cancelled => p.muted,
    }
}

fn render_batch_strip(snapshot: &Snapshot, status_color: gpui::Rgba, p: &Palette) -> gpui::Div {
    let fraction = snapshot.progress().map(|f| f.clamp(0.0, 1.0) as f32);
    let speed = snapshot.speed();
    let mut parts = vec![format!("共 {} 项", snapshot.batch_size())];
    if snapshot.downloading() > 0 {
        parts.push(format!("运行中 {}", snapshot.downloading()));
    }
    if snapshot.queued() > 0 {
        parts.push(format!("排队 {}", snapshot.queued()));
    }
    if snapshot.paused() > 0 {
        parts.push(format!("已暂停 {}", snapshot.paused()));
    }
    if snapshot.completed() > 0 {
        parts.push(format!("已完成 {}", snapshot.completed()));
    }
    if snapshot.cancelled() > 0 {
        parts.push(format!("已取消 {}", snapshot.cancelled()));
    }
    if snapshot.failed() > 0 {
        parts.push(format!("失败 {}", snapshot.failed()));
    }

    div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap_2()
        .px(px(16.))
        .py(px(10.))
        .rounded_lg()
        .bg(p.surface)
        .border_1()
        .border_color(p.border)
        .text_xs()
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(status_color)
                        .child(snapshot.phase.label()),
                )
                .child(div().text_color(p.muted).child(parts.join(" · "))),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .text_color(p.muted)
                .when(speed > 0, |el| {
                    el.child(div().text_color(p.accent).child(
                        if snapshot.phase == Phase::Running {
                            format!("总速度 {}/s", format_bytes(speed))
                        } else {
                            format!("平均 {}/s", format_bytes(speed))
                        },
                    ))
                })
                .when_some(fraction, |el, frac| {
                    el.child(format!("总进度 {:.1}%", frac * 100.0))
                }),
        )
}

fn render_batch_summary(snapshot: &Snapshot, status_color: gpui::Rgba, p: &Palette) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p(px(20.))
        .rounded_xl()
        .bg(p.surface)
        .border_1()
        .border_color(p.border)
        .child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .child(icon("download", status_color, 20.))
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(status_color)
                        .child(snapshot.phase.label()),
                ),
        )
        .when(!snapshot.output_dir.as_os_str().is_empty(), |el| {
            el.child(
                div()
                    .text_xs()
                    .text_color(p.muted)
                    .truncate()
                    .child(format!("保存到  {}", snapshot.output_dir.display())),
            )
        })
}
