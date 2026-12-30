use super::*;
use feiwu::queue::FileProgress;

const MAX_VISIBLE_LOGS: usize = 300;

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

    fn task_commands(&self, snapshot: &Snapshot, p: &Palette, cx: &mut Context<Self>) -> gpui::Div {
        let mut commands = div().flex().flex_wrap().items_center().gap_2();
        if snapshot.phase == Phase::Paused {
            commands = commands.child(
                primary("resume-download", "继续下载", p)
                    .on_click(cx.listener(Self::resume_download)),
            );
        } else if snapshot.phase == Phase::Running {
            commands = commands.child(
                button("pause-download", "暂停下载", p).on_click(cx.listener(Self::pause_download)),
            );
        }
        commands = commands
            .child(
                button("open-download-dir", "打开下载文件夹", p)
                    .on_click(cx.listener(Self::open_download_dir)),
            )
            .child(button("task-history", "下载记录", p).on_click(cx.listener(Self::show_history)));
        if !self.history.lock().unwrap().is_empty() {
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
                            cx.notify();
                        }),
                    ))
                };
        }
        commands
    }

    pub(super) fn render_tasks(
        &mut self,
        snapshot: &Snapshot,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let status_color = phase_color(snapshot.phase, p);
        let content = if matches!(snapshot.phase, Phase::Idle | Phase::Empty) {
            div()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_3()
                .h(px(220.))
                .rounded_xl()
                .bg(p.surface)
                .border_1()
                .border_color(p.border)
                .child(icon("download", p.muted, 42.))
                .child(div().text_color(status_color).child(snapshot.phase.label()))
                .child(primary("task-home", "选择文件", p).on_click(cx.listener(Self::show_home)))
        } else {
            render_batch_summary(snapshot, status_color, p)
        };

        let active_files = (!snapshot.files.is_empty()).then(|| {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_sm()
                        .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(format!(
                            "正在下载（{}/{}）",
                            snapshot.files.len(),
                            snapshot.limits.concurrent_tasks
                        )))
                        .when(snapshot.queued() > 0, |el| {
                            el.child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(format!("另有 {} 个文件排队等待", snapshot.queued())),
                            )
                        }),
                )
                .children(
                    snapshot
                        .files
                        .values()
                        .map(|file| render_active_file(file, snapshot.phase, p)),
                )
        });

        let seq = snapshot.logs.seq();
        if seq != self.seen_logs {
            let near_bottom = self.seen_logs == 0
                || self.log_scroll.offset().y + self.log_scroll.max_offset().height <= px(32.);
            if near_bottom {
                self.log_scroll.scroll_to_bottom();
            }
            self.seen_logs = seq;
        }

        let log_section = self.render_logs(snapshot, p, cx);

        div()
            .flex()
            .flex_col()
            .gap_5()
            .p(px(32.))
            .child(heading("任务"))
            .child(self.task_commands(snapshot, p, cx))
            .when(self.confirm_clear, |el| {
                el.child(
                    div()
                        .text_color(p.muted)
                        .text_sm()
                        .child("清空后，已下载的文件仍会保留在电脑上。"),
                )
            })
            .child(content)
            .when_some(active_files, |el, list| el.child(list))
            .child(log_section)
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
        let total_lines = snapshot.logs.lines().len();
        let skipped = total_lines.saturating_sub(MAX_VISIBLE_LOGS);

        let header = div()
            .flex()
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
                        "单文件 {} 路 · 同时 {} 个任务",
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

        let body = if snapshot.logs.is_empty() {
            div()
                .h(px(140.))
                .w_full()
                .rounded_lg()
                .bg(p.sidebar)
                .border_1()
                .border_color(p.border)
                .flex()
                .items_center()
                .justify_center()
                .px(px(16.))
                .text_xs()
                .text_color(p.muted)
                .child("开始下载后，这里会按时间显示分片规划、速度、重试与错误日志。")
                .into_any_element()
        } else {
            div()
                .id("logs-scroll")
                .h(px(260.))
                .w_full()
                .p(px(14.))
                .rounded_lg()
                .bg(p.sidebar)
                .border_1()
                .border_color(p.border)
                .overflow_y_scroll()
                .track_scroll(&self.log_scroll)
                .flex()
                .flex_col()
                .gap_1()
                .text_xs()
                .line_height(px(18.))
                .when(skipped > 0, |el| {
                    el.child(div().text_color(p.muted).mb(px(4.)).child(format!(
                        "仅展示最近 {MAX_VISIBLE_LOGS} 条日志，点击「复制日志」可复制全部 {total_lines} 条。"
                    )))
                })
                .children(snapshot.logs.lines().iter().skip(skipped).map(|line| {
                    let color = match line.level {
                        Level::Error => p.danger,
                        Level::Warn => p.accent,
                        Level::Info => p.text,
                        Level::Debug => p.muted,
                    };
                    div()
                        .w_full()
                        .text_color(color)
                        .child(line.text.to_string())
                }))
                .into_any_element()
        };

        div().flex().flex_col().gap_3().child(header).child(body)
    }
}

fn phase_color(phase: Phase, p: &Palette) -> gpui::Rgba {
    match phase {
        Phase::Failed => p.danger,
        Phase::Completed => p.success,
        Phase::Paused | Phase::Partial => p.accent,
        Phase::Idle | Phase::Planning | Phase::Running | Phase::Empty => p.text,
    }
}

fn render_batch_summary(snapshot: &Snapshot, status_color: gpui::Rgba, p: &Palette) -> gpui::Div {
    let fraction = snapshot.progress().map(|f| f.clamp(0.0, 1.0) as f32);
    let bar_color = match snapshot.phase {
        Phase::Failed => p.danger,
        Phase::Completed => p.success,
        _ => p.accent,
    };
    let title = if snapshot.phase == Phase::Planning {
        "正在整理下载任务…".to_owned()
    } else if snapshot.batch_size == 1 {
        snapshot
            .files
            .values()
            .next()
            .map(|file| file.name.clone())
            .unwrap_or_else(|| "共 1 项任务".to_owned())
    } else if snapshot.batch_size > 1 {
        format!("共 {} 项任务", snapshot.batch_size)
    } else {
        snapshot.phase.label().to_owned()
    };

    let bytes_text = if fraction.is_some() && snapshot.total > 0 {
        format!(
            "{} / {}",
            format_bytes(snapshot.written),
            format_bytes(snapshot.total)
        )
    } else if snapshot.written > 0 {
        format!("已写入 {}，总大小待确认", format_bytes(snapshot.written))
    } else if snapshot.phase == Phase::Planning {
        "正在确认文件大小…".to_owned()
    } else {
        "0 B".to_owned()
    };

    let speed = snapshot.speed();
    let metrics = if speed > 0 {
        match snapshot.phase {
            Phase::Running => format!("{bytes_text} · {}/s", format_bytes(speed)),
            Phase::Completed | Phase::Partial | Phase::Failed => {
                format!("{bytes_text} · 平均 {}/s", format_bytes(speed))
            }
            _ => bytes_text,
        }
    } else {
        bytes_text
    };

    div()
        .flex()
        .flex_col()
        .gap_3()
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
                .child(icon("download", status_color, 22.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .text_lg()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(title),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_sm()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(status_color)
                        .child(snapshot.phase.label()),
                ),
        )
        .child(
            div()
                .w_full()
                .h(px(7.))
                .bg(p.surface_alt)
                .rounded_full()
                .child(
                    div()
                        .h_full()
                        .w(relative(fraction.unwrap_or(0.0)))
                        .rounded_full()
                        .bg(bar_color),
                ),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .justify_between()
                .gap_2()
                .text_sm()
                .text_color(p.muted)
                .child(metrics)
                .when_some(fraction, |el, frac| {
                    el.child(format!("{:.1}%", frac * 100.0))
                }),
        )
        .when(snapshot.batch_size > 0, |el| {
            el.child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_3()
                    .text_xs()
                    .text_color(p.muted)
                    .child(format!(
                        "运行中 {} · 排队 {} · 已完成 {}",
                        snapshot.files.len(),
                        snapshot.queued(),
                        snapshot.completed
                    ))
                    .when(snapshot.failed > 0, |row| {
                        row.child(
                            div()
                                .text_color(p.danger)
                                .child(format!("{} 项失败，请查看下方日志", snapshot.failed)),
                        )
                    }),
            )
        })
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

fn render_active_file(file: &FileProgress, phase: Phase, p: &Palette) -> gpui::Div {
    let fraction = file
        .total
        .filter(|total| *total > 0)
        .map(|total| (file.written as f64 / total as f64).clamp(0.0, 1.0) as f32);
    let speed = file.speed();
    let right_label = if phase == Phase::Paused {
        "已暂停".to_owned()
    } else if speed > 0 {
        format!("{}/s", format_bytes(speed))
    } else {
        "连接中…".to_owned()
    };
    let mut detail = match file.total {
        Some(total) => format!("{} / {}", format_bytes(file.written), format_bytes(total)),
        None => format!("已写入 {}", format_bytes(file.written)),
    };
    if let Some(connections) = file.connections {
        detail.push_str(&format!(" · 最多 {connections} 路"));
    }

    div()
        .flex()
        .flex_col()
        .gap_2()
        .px(px(16.))
        .py(px(12.))
        .rounded_lg()
        .bg(p.surface)
        .border_1()
        .border_color(p.border)
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(icon("file", p.muted, 17.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .text_sm()
                        .child(file.name.clone()),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(if phase == Phase::Running && speed > 0 {
                            p.accent
                        } else {
                            p.muted
                        })
                        .child(right_label),
                ),
        )
        .child(
            div()
                .w_full()
                .h(px(5.))
                .bg(p.surface_alt)
                .rounded_full()
                .child(
                    div()
                        .h_full()
                        .w(relative(fraction.unwrap_or(0.0)))
                        .rounded_full()
                        .bg(p.accent),
                ),
        )
        .child(
            div()
                .flex()
                .justify_between()
                .gap_2()
                .text_xs()
                .text_color(p.muted)
                .child(detail)
                .when_some(fraction, |el, frac| {
                    el.child(format!("{:.1}%", frac * 100.0))
                }),
        )
}
