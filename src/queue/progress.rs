use super::Limits;
use crate::{
    DownloadEvent, DownloadResult,
    batch::{Plan, PlannedFile},
    run_log::{Level, RunLog, event_message, format_bytes, rate},
};
use anyhow::Result;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Idle,
    Planning,
    Running,
    Paused,
    Completed,
    Partial,
    Failed,
    Empty,
}

impl Phase {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "暂无下载任务",
            Self::Planning => "正在整理文件…",
            Self::Running => "下载中",
            Self::Paused => "已暂停",
            Self::Completed => "已完成",
            Self::Partial => "部分完成",
            Self::Failed => "下载失败",
            Self::Empty => "所选文件夹中没有可下载的文件",
        }
    }
}

// 用单调时钟统计实际工作时间。暂停期间不计算耗时、速度或无进展告警。
#[derive(Debug, Clone, Default)]
struct Clock {
    start: Option<Instant>,
    accumulated: Duration,
}

impl Clock {
    fn elapsed(&self) -> Duration {
        self.accumulated + self.start.map(|since| since.elapsed()).unwrap_or_default()
    }

    fn stop(&mut self) {
        self.accumulated = self.elapsed();
        self.start = None;
    }

    fn start(&mut self) {
        self.start = Some(Instant::now());
    }
}

#[derive(Debug, Clone, Default)]
struct Meter {
    bytes: u64,
    sample_bytes: u64,
    sample_at: Duration,
    speed: u64,
}

impl Meter {
    fn sample(&mut self, now: Duration) {
        let elapsed = now.saturating_sub(self.sample_at);
        if elapsed >= Duration::from_secs(1) {
            self.speed = rate(self.bytes.saturating_sub(self.sample_bytes), elapsed);
            self.sample_bytes = self.bytes;
            self.sample_at = now;
        }
    }
}

#[derive(Debug, Clone)]
pub struct FileProgress {
    pub name: String,
    pub written: u64,
    pub total: Option<u64>,
    pub connections: Option<usize>,
    started: Duration,
    meter: Meter,
    retries: usize,
    last_data: Duration,
    warned: bool,
}

impl FileProgress {
    pub fn speed(&self) -> u64 {
        self.meter.speed
    }
}

#[derive(Debug, Default, Clone)]
pub struct DownloadState {
    pub phase: Phase,
    pub limits: Limits,
    pub output_dir: PathBuf,
    pub files: BTreeMap<usize, FileProgress>,
    pub batch_size: usize,
    pub completed: usize,
    pub failed: usize,
    pub written: u64,
    pub total: u64,
    pub logs: RunLog,
    pub(super) pause: Arc<AtomicBool>,
    unknown_sizes: usize,
    clock: Clock,
    meter: Meter,
    report_at: Duration,
    report_bytes: u64,
}

impl DownloadState {
    pub fn active(&self) -> bool {
        matches!(self.phase, Phase::Planning | Phase::Running | Phase::Paused)
    }

    pub fn queued(&self) -> usize {
        self.batch_size
            .saturating_sub(self.completed + self.failed + self.files.len())
    }

    pub fn progress(&self) -> Option<f64> {
        if self.unknown_sizes > 0 {
            None
        } else if self.total > 0 {
            Some((self.written as f64 / self.total as f64).min(1.0))
        } else {
            (self.phase == Phase::Completed).then_some(1.0)
        }
    }

    pub fn speed(&self) -> u64 {
        match self.phase {
            Phase::Running => self.meter.speed,
            Phase::Completed | Phase::Partial | Phase::Failed => {
                rate(self.meter.bytes, self.clock.elapsed())
            }
            _ => 0,
        }
    }

    pub fn prepare(&mut self, output_dir: PathBuf, limits: Limits, count: usize) {
        *self = Self {
            phase: Phase::Planning,
            output_dir,
            limits: limits.normalized(),
            logs: std::mem::take(&mut self.logs),
            ..Self::default()
        };
        self.logs.push(
            Level::Info,
            format!(
                "正在整理 {count} 项，单文件最多 {} 路，同时下载最多 {} 个文件",
                self.limits.connections, self.limits.concurrent_tasks,
            ),
        );
    }

    pub fn set_limits(&mut self, limits: Limits) {
        self.limits = limits.normalized();
        if self.active() {
            self.logs.push(
                Level::Info,
                format!(
                    "已调整下载设置，同时最多 {} 个任务，新开始的文件最多 {} 路",
                    self.limits.concurrent_tasks, self.limits.connections
                ),
            );
        }
    }

    pub fn set_paused(&mut self, paused: bool) {
        match (self.phase, paused) {
            (Phase::Running, true) => {
                self.pause.store(true, Ordering::Relaxed);
                self.clock.stop();
                self.phase = Phase::Paused;
                self.meter.speed = 0;
                for file in self.files.values_mut() {
                    file.meter.speed = 0;
                }
                self.logs.push(
                    Level::Info,
                    format!(
                        "下载已暂停，{} 个文件暂停，{} 个等待下载",
                        self.files.len(),
                        self.queued()
                    ),
                );
            }
            (Phase::Paused, false) => {
                self.clock.start();
                self.phase = Phase::Running;
                self.pause.store(false, Ordering::Relaxed);
                self.logs.push(
                    Level::Info,
                    format!("下载已继续，{} 个文件恢复下载", self.files.len()),
                );
            }
            _ => {}
        }
    }

    pub fn fail(&mut self, error: &anyhow::Error) {
        self.clock.stop();
        self.phase = Phase::Failed;
        self.logs
            .push(Level::Error, format!("无法启动下载：{error}"));
    }

    pub fn clear_completed(&mut self) {
        if self.phase == Phase::Completed {
            let limits = self.limits;
            let logs = std::mem::take(&mut self.logs);
            *self = Self {
                limits,
                logs,
                ..Self::default()
            };
        }
        self.logs.push(Level::Info, "已清空完成记录");
    }

    pub(super) fn begin(&mut self, plan: &Plan) {
        self.batch_size = plan.files.len() + plan.errors.len();
        self.failed = plan.errors.len();
        for error in &plan.errors {
            self.logs.push(Level::Error, error);
        }
        for item in &plan.files {
            if let Some(size) = item.file.size {
                self.total = self.total.saturating_add(size);
            } else {
                self.unknown_sizes += 1;
            }
        }
        let size = if self.unknown_sizes == 0 {
            format!("共 {}", format_bytes(self.total))
        } else {
            format!("{} 个文件的大小待确认", self.unknown_sizes)
        };
        self.logs.push(
            Level::Info,
            format!("下载队列：{} 个文件，{size}", plan.files.len()),
        );
        self.phase = Phase::Running;
        self.clock.start();
    }

    pub(super) fn start_file(&mut self, index: usize, item: &PlannedFile) {
        let now = self.clock.elapsed();
        let name = item
            .output
            .strip_prefix(&self.output_dir)
            .unwrap_or(&item.output)
            .display()
            .to_string();
        self.logs.push(
            Level::Info,
            format!(
                "开始下载「{name}」，单文件连接上限 {} 路",
                self.limits.connections
            ),
        );
        self.files.insert(
            index,
            FileProgress {
                name,
                total: item.file.size,
                written: 0,
                connections: None,
                started: now,
                meter: Meter {
                    sample_at: now,
                    ..Default::default()
                },
                retries: 0,
                last_data: now,
                warned: false,
            },
        );
    }

    pub(super) fn update_file(&mut self, index: usize, event: DownloadEvent) {
        let Some(file) = self.files.get_mut(&index) else {
            return;
        };
        if let Some((level, message)) = event_message(&event) {
            self.logs.push(level, format!("「{}」{message}", file.name));
        }
        let (written, total, restored) = match event {
            DownloadEvent::Planned {
                connections,
                total,
                resumed,
                ..
            } => {
                file.connections = Some(connections);
                (resumed, total, true)
            }
            DownloadEvent::Retry { .. } => {
                file.retries += 1;
                return;
            }
            DownloadEvent::Progress { written, total, .. } => (written, total, false),
            DownloadEvent::Finished(_) => return,
        };
        if file.total != Some(total) {
            if file.total.is_none() {
                self.unknown_sizes = self.unknown_sizes.saturating_sub(1);
            }
            self.total = self
                .total
                .saturating_sub(file.total.unwrap_or(0))
                .saturating_add(total);
            file.total = Some(total);
        }
        let delta = written.saturating_sub(file.written);
        if !restored && delta > 0 {
            file.last_data = self.clock.elapsed();
            file.warned = false;
            file.meter.bytes = file.meter.bytes.saturating_add(delta);
            self.meter.bytes = self.meter.bytes.saturating_add(delta);
        }
        self.written = self
            .written
            .saturating_sub(file.written)
            .saturating_add(written);
        file.written = written;
    }

    pub(super) fn tick(&mut self) {
        if self.phase == Phase::Running {
            self.sample(self.clock.elapsed());
        }
    }

    fn sample(&mut self, now: Duration) {
        self.meter.sample(now);
        for file in self.files.values_mut() {
            file.meter.sample(now);
            let gap = now.saturating_sub(file.last_data).as_secs();
            if gap >= 20 && !file.warned {
                self.logs.push(
                    Level::Warn,
                    format!(
                        "「{}」已连续 {gap} 秒没有收到新数据，正在等待服务器响应",
                        file.name
                    ),
                );
                file.warned = true;
            }
        }
        let elapsed = now.saturating_sub(self.report_at);
        if elapsed >= Duration::from_secs(10) {
            let speed = rate(self.meter.bytes.saturating_sub(self.report_bytes), elapsed);
            self.report_at = now;
            self.report_bytes = self.meter.bytes;
            let progress = self
                .progress()
                .map(|fraction| format!("总进度 {:.1}%", fraction * 100.0))
                .unwrap_or_else(|| format!("已写入 {}，总大小待确认", format_bytes(self.written)));
            self.logs.push(Level::Info, format!(
                "下载中：共 {} 项，{} 个运行中，{} 个排队，已完成 {} 个，失败 {} 个，总速度 {}/s，{progress}",
                self.batch_size, self.files.len(), self.queued(), self.completed, self.failed, format_bytes(speed),
            ));
        }
    }

    pub(super) fn finish_file(&mut self, index: usize, result: &Result<DownloadResult>) {
        if let Ok(result) = result {
            self.update_file(
                index,
                DownloadEvent::Progress {
                    written: result.total,
                    total: result.total,
                    state: "finished".into(),
                },
            );
        }
        let Some(file) = self.files.remove(&index) else {
            return;
        };
        let elapsed = self.clock.elapsed().saturating_sub(file.started);
        match result {
            Ok(result) => {
                self.completed += 1;
                let speed = rate(file.meter.bytes, elapsed);
                self.logs.push(Level::Info, format!(
                    "「{}」下载完成，文件 {}，本次传输 {}，用时 {:.1} 秒，平均 {}/s，共 {} 片，重试 {} 次",
                    file.name, format_bytes(result.total), format_bytes(file.meter.bytes),
                    elapsed.as_secs_f64(), format_bytes(speed), result.segments, file.retries,
                ));
                if let Some(connections) = file.connections.filter(|n| *n > 1) {
                    self.logs.push(
                        Level::Debug,
                        format!(
                            "「{}」按 {connections} 路折算每路平均 {}/s，总速度约 {:.2} Mbps",
                            file.name,
                            format_bytes(speed / connections as u64),
                            speed as f64 * 8.0 / 1_000_000.0,
                        ),
                    );
                }
            }
            Err(error) => {
                self.failed += 1;
                if file.total.is_none() {
                    self.unknown_sizes = self.unknown_sizes.saturating_sub(1);
                }
                self.logs.push(
                    Level::Error,
                    format!(
                        "「{}」下载失败，已写入 {}，重试 {} 次。{error}",
                        file.name,
                        format_bytes(file.written),
                        file.retries,
                    ),
                );
            }
        }
    }

    pub(super) fn finish(&mut self) {
        self.clock.stop();
        self.phase = match (self.completed, self.failed) {
            (0, 0) => Phase::Empty,
            (_, 0) => Phase::Completed,
            (0, _) => Phase::Failed,
            _ => Phase::Partial,
        };
        let elapsed = self.clock.elapsed();
        let level = match self.phase {
            Phase::Failed => Level::Error,
            Phase::Partial => Level::Warn,
            _ => Level::Info,
        };
        self.logs.push(
            level,
            format!(
                "队列结束：{} 个完成，{} 个失败，本次传输 {}，用时 {:.1} 秒，平均 {}/s",
                self.completed,
                self.failed,
                format_bytes(self.meter.bytes),
                elapsed.as_secs_f64(),
                format_bytes(self.speed()),
            ),
        );
    }
}
