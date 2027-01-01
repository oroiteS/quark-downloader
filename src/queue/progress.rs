use super::Limits;
use crate::{
    Cancelled, DownloadEvent, DownloadResult,
    batch::{Plan, PlannedFile},
    downloader::{qmeta_path, qmeta_tmp_path},
    run_log::{Level, RunLog, event_message, format_bytes, rate},
};
use anyhow::Result;
use std::{
    fs,
    path::{Path, PathBuf},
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
    Cancelled,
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
            Self::Cancelled => "已取消",
            Self::Failed => "下载失败",
            Self::Empty => "所选文件夹中没有可下载的文件",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatus {
    Queued,
    Downloading,
    Paused,
    Cancelling,
    Completed,
    Cancelled,
    Failed,
}

impl TaskStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "排队中",
            Self::Downloading => "下载中",
            Self::Paused => "已暂停",
            Self::Cancelling => "取消中…",
            Self::Completed => "已完成",
            Self::Cancelled => "已取消",
            Self::Failed => "下载失败",
        }
    }
}

pub(super) enum Dispatch {
    Start,
    Wait,
    Drop,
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
        if self.start.is_none() {
            self.start = Some(Instant::now());
        }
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
pub struct TaskEntry {
    pub id: u64,
    pub name: String,
    pub output: PathBuf,
    pub status: TaskStatus,
    pub written: u64,
    pub total: Option<u64>,
    pub connections: Option<usize>,
    pub error: Option<String>,
    started: Option<Duration>,
    meter: Meter,
    retries: usize,
    last_data: Duration,
    warned: bool,
    pause: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    delete_on_finish: bool,
    remove_on_finish: bool,
}

impl TaskEntry {
    pub fn speed(&self) -> u64 {
        if self.status == TaskStatus::Downloading {
            self.meter.speed
        } else {
            0
        }
    }

    pub fn progress(&self) -> Option<f64> {
        if self.status == TaskStatus::Completed {
            return Some(1.0);
        }
        self.total.map(|total| {
            if total > 0 {
                (self.written as f64 / total as f64).min(1.0)
            } else {
                0.0
            }
        })
    }

    pub fn is_live(&self) -> bool {
        matches!(
            self.status,
            TaskStatus::Queued
                | TaskStatus::Downloading
                | TaskStatus::Paused
                | TaskStatus::Cancelling
        )
    }

    pub fn is_started_live(&self) -> bool {
        self.started.is_some()
            && matches!(
                self.status,
                TaskStatus::Downloading | TaskStatus::Paused | TaskStatus::Cancelling
            )
    }

    pub fn can_pause(&self) -> bool {
        matches!(self.status, TaskStatus::Queued | TaskStatus::Downloading)
    }

    pub fn can_resume(&self) -> bool {
        self.status == TaskStatus::Paused
    }

    pub fn can_cancel(&self) -> bool {
        matches!(
            self.status,
            TaskStatus::Queued | TaskStatus::Downloading | TaskStatus::Paused
        )
    }

    pub fn can_play(&self) -> bool {
        (self.status == TaskStatus::Completed || self.written > 0) && self.output.is_file()
    }
}

#[derive(Debug, Default, Clone)]
pub struct DownloadState {
    pub phase: Phase,
    pub limits: Limits,
    pub output_dir: PathBuf,
    pub tasks: Vec<TaskEntry>,
    pub logs: RunLog,
    next_id: u64,
    plan_errors: usize,
    empty_plan: bool,
    clock: Clock,
    meter: Meter,
    report_at: Duration,
    report_bytes: u64,
}

impl DownloadState {
    pub fn active(&self) -> bool {
        matches!(self.phase, Phase::Planning | Phase::Running | Phase::Paused)
    }

    pub fn batch_size(&self) -> usize {
        self.tasks.len() + self.plan_errors
    }

    pub fn downloading(&self) -> usize {
        self.tasks
            .iter()
            .filter(|task| task.status == TaskStatus::Downloading)
            .count()
    }

    pub fn queued(&self) -> usize {
        self.tasks
            .iter()
            .filter(|task| task.status == TaskStatus::Queued)
            .count()
    }

    pub fn paused(&self) -> usize {
        self.tasks
            .iter()
            .filter(|task| task.status == TaskStatus::Paused)
            .count()
    }

    pub fn completed(&self) -> usize {
        self.tasks
            .iter()
            .filter(|task| task.status == TaskStatus::Completed)
            .count()
    }

    pub fn failed(&self) -> usize {
        self.tasks
            .iter()
            .filter(|task| task.status == TaskStatus::Failed)
            .count()
            + self.plan_errors
    }

    pub fn cancelled(&self) -> usize {
        self.tasks
            .iter()
            .filter(|task| task.status == TaskStatus::Cancelled)
            .count()
    }

    pub fn has_pausable(&self) -> bool {
        self.tasks.iter().any(TaskEntry::can_pause)
    }

    pub fn has_resumable(&self) -> bool {
        self.tasks.iter().any(TaskEntry::can_resume)
    }

    pub fn written(&self) -> u64 {
        self.tasks
            .iter()
            .filter(|task| task.status != TaskStatus::Cancelled)
            .map(|task| task.written)
            .fold(0u64, u64::saturating_add)
    }

    pub fn total(&self) -> u64 {
        self.tasks
            .iter()
            .filter(|task| task.status != TaskStatus::Cancelled)
            .filter_map(|task| task.total)
            .fold(0u64, u64::saturating_add)
    }

    pub fn progress(&self) -> Option<f64> {
        let relevant = self.tasks.iter().filter(|task| {
            task.status != TaskStatus::Cancelled
                && !(task.status == TaskStatus::Failed && task.total.is_none())
        });
        let mut unknown = false;
        let mut written = 0u64;
        let mut total = 0u64;
        for task in relevant {
            match task.total {
                Some(size) => {
                    total = total.saturating_add(size);
                    written = written.saturating_add(task.written);
                }
                None => unknown = true,
            }
        }
        if unknown {
            None
        } else if total > 0 {
            Some((written as f64 / total as f64).min(1.0))
        } else {
            (self.phase == Phase::Completed).then_some(1.0)
        }
    }

    pub fn speed(&self) -> u64 {
        match self.phase {
            Phase::Running => self.meter.speed,
            Phase::Completed | Phase::Partial | Phase::Failed | Phase::Cancelled => {
                rate(self.meter.bytes, self.clock.elapsed())
            }
            _ => 0,
        }
    }

    pub fn prepare(&mut self, output_dir: PathBuf, limits: Limits, count: usize) {
        let next_id = self.next_id;
        *self = Self {
            phase: Phase::Planning,
            output_dir,
            limits: limits.normalized(),
            logs: std::mem::take(&mut self.logs),
            next_id,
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
        if paused {
            self.pause_all();
        } else {
            self.resume_all();
        }
    }

    pub fn pause_all(&mut self) {
        let mut count = 0usize;
        for task in &mut self.tasks {
            if task.can_pause() {
                task.pause.store(true, Ordering::Relaxed);
                task.status = TaskStatus::Paused;
                task.meter.speed = 0;
                count += 1;
            }
        }
        if count > 0 {
            self.sync_phase();
            self.logs
                .push(Level::Info, format!("下载已暂停，{count} 个任务已暂停"));
        }
    }

    pub fn resume_all(&mut self) {
        let now = self.clock.elapsed();
        let mut count = 0usize;
        for task in &mut self.tasks {
            if task.can_resume() {
                task.pause.store(false, Ordering::Relaxed);
                if task.started.is_some() {
                    task.status = TaskStatus::Downloading;
                    task.last_data = now;
                    task.warned = false;
                } else {
                    task.status = TaskStatus::Queued;
                }
                count += 1;
            }
        }
        if count > 0 {
            self.sync_phase();
            self.logs
                .push(Level::Info, format!("下载已继续，{count} 个任务恢复下载"));
        }
    }

    pub fn pause_tasks(&mut self, ids: &[u64]) {
        let mut paused = Vec::new();
        for task in &mut self.tasks {
            if ids.contains(&task.id) && task.can_pause() {
                task.pause.store(true, Ordering::Relaxed);
                task.status = TaskStatus::Paused;
                task.meter.speed = 0;
                paused.push(task.name.clone());
            }
        }
        for name in paused {
            self.logs.push(Level::Info, format!("已暂停「{name}」"));
        }
        self.sync_phase();
    }

    pub fn resume_tasks(&mut self, ids: &[u64]) {
        let now = self.clock.elapsed();
        let mut resumed = Vec::new();
        for task in &mut self.tasks {
            if ids.contains(&task.id) && task.can_resume() {
                task.pause.store(false, Ordering::Relaxed);
                let requeued = task.started.is_none();
                if requeued {
                    task.status = TaskStatus::Queued;
                } else {
                    task.status = TaskStatus::Downloading;
                    task.last_data = now;
                    task.warned = false;
                }
                resumed.push((task.name.clone(), requeued));
            }
        }
        for (name, requeued) in resumed {
            if requeued {
                self.logs
                    .push(Level::Info, format!("已恢复「{name}」，重新加入队列"));
            } else {
                self.logs.push(Level::Info, format!("已恢复「{name}」"));
            }
        }
        self.sync_phase();
    }

    pub fn cancel_tasks(&mut self, ids: &[u64]) {
        let mut immediate = Vec::new();
        let mut stopping = Vec::new();
        for task in &mut self.tasks {
            if !ids.contains(&task.id) || !task.can_cancel() {
                continue;
            }
            task.meter.speed = 0;
            if task.is_started_live() {
                task.status = TaskStatus::Cancelling;
                task.delete_on_finish = true;
                task.cancel.store(true, Ordering::Relaxed);
                task.pause.store(false, Ordering::Relaxed);
                stopping.push(task.name.clone());
            } else {
                task.status = TaskStatus::Cancelled;
                task.written = 0;
                immediate.push(task.name.clone());
            }
        }
        for name in immediate {
            self.logs.push(Level::Info, format!("已取消「{name}」"));
        }
        for name in stopping {
            self.logs.push(
                Level::Info,
                format!("已请求取消：「{name}」（将清理本地分片与未下完的部分）"),
            );
        }
        self.sync_phase();
    }

    pub fn delete_local_tasks(&mut self, ids: &[u64]) {
        let mut to_remove = Vec::new();
        let mut pending_logs: Vec<(Level, String)> = Vec::new();
        let snapshot_paths: Vec<(u64, PathBuf, bool)> = self
            .tasks
            .iter()
            .map(|t| (t.id, t.output.clone(), t.is_live()))
            .collect();

        for task in &mut self.tasks {
            if !ids.contains(&task.id) {
                continue;
            }
            let shared_path = snapshot_paths.iter().any(|(other_id, other_path, live)| {
                *live && !ids.contains(other_id) && same_path(other_path, &task.output)
            });
            if task.is_started_live() {
                task.status = TaskStatus::Cancelling;
                task.cancel.store(true, Ordering::Relaxed);
                task.pause.store(false, Ordering::Relaxed);
                task.remove_on_finish = true;
                task.delete_on_finish = !shared_path;
                task.meter.speed = 0;
                if shared_path {
                    pending_logs.push((
                        Level::Warn,
                        format!(
                            "同一路径还有其它活跃任务，仅取消并移除任务行，保留本地文件：「{}」",
                            task.name
                        ),
                    ));
                } else {
                    pending_logs.push((
                        Level::Info,
                        format!(
                            "已请求删除本地文件：「{}」（正在停止下载并清理本地残留）",
                            task.name
                        ),
                    ));
                }
            } else {
                to_remove.push((task.id, task.name.clone(), task.output.clone(), shared_path));
            }
        }

        if !to_remove.is_empty() {
            self.tasks
                .retain(|task| !to_remove.iter().any(|(id, ..)| *id == task.id));
            for (_, name, output, shared_path) in to_remove {
                if shared_path {
                    pending_logs.push((
                        Level::Warn,
                        format!("同一路径还有其它活跃任务，仅移除任务行，保留本地文件：「{name}」"),
                    ));
                } else {
                    let (freed, deleted_any, error) = remove_local_files(&output);
                    if let Some(err) = error {
                        pending_logs
                            .push((Level::Error, format!("删除本地文件「{name}」失败：{err}")));
                    } else if deleted_any {
                        pending_logs.push((
                            Level::Info,
                            format!("已删除本地文件「{name}」（释放 {}）。", format_bytes(freed)),
                        ));
                    } else {
                        pending_logs.push((
                            Level::Info,
                            format!("已移除任务「{name}」（本地尚无已写入文件）。"),
                        ));
                    }
                }
            }
        }

        for (level, message) in pending_logs {
            self.logs.push(level, message);
        }
        self.sync_phase();
        if !self.active() && self.tasks.is_empty() {
            self.phase = Phase::Idle;
        }
    }

    pub fn remove_task_records(&mut self, ids: &[u64]) {
        let mut removed = Vec::new();
        let mut stopping = Vec::new();
        for task in &mut self.tasks {
            if !ids.contains(&task.id) {
                continue;
            }
            if task.is_started_live() {
                task.status = TaskStatus::Cancelling;
                task.cancel.store(true, Ordering::Relaxed);
                task.pause.store(false, Ordering::Relaxed);
                task.delete_on_finish = false;
                task.remove_on_finish = true;
                task.meter.speed = 0;
                stopping.push(task.name.clone());
            } else {
                removed.push((task.id, task.name.clone()));
            }
        }
        if !removed.is_empty() {
            self.tasks
                .retain(|task| !removed.iter().any(|(id, _)| *id == task.id));
        }
        for (_, name) in removed {
            self.logs
                .push(Level::Info, format!("已移除任务记录：「{name}」"));
        }
        for name in stopping {
            self.logs.push(
                Level::Info,
                format!("正在停止并移除记录（保留本地文件）：「{name}」"),
            );
        }
        self.sync_phase();
        if !self.active() && self.tasks.is_empty() {
            self.phase = Phase::Idle;
        }
    }

    pub fn fail(&mut self, error: &anyhow::Error) {
        self.clock.stop();
        self.phase = Phase::Failed;
        self.logs
            .push(Level::Error, format!("无法启动下载：{error}"));
    }

    pub fn clear_completed(&mut self) {
        self.tasks
            .retain(|task| task.status != TaskStatus::Completed);
        if !self.active() && self.tasks.is_empty() {
            let limits = self.limits;
            let logs = std::mem::take(&mut self.logs);
            let next_id = self.next_id;
            *self = Self {
                limits,
                logs,
                next_id,
                ..Self::default()
            };
        }
        self.logs.push(Level::Info, "已清空完成记录");
    }

    pub(super) fn begin(&mut self, plan: Plan) -> Vec<(u64, PlannedFile)> {
        self.plan_errors = plan.errors.len();
        self.empty_plan = plan.files.is_empty() && plan.errors.is_empty();
        for error in &plan.errors {
            self.logs.push(Level::Error, error);
        }

        let mut queued = Vec::with_capacity(plan.files.len());
        let mut unknown = 0usize;
        let mut known_total = 0u64;
        for item in plan.files {
            self.next_id += 1;
            let id = self.next_id;
            let name = item
                .output
                .strip_prefix(&self.output_dir)
                .unwrap_or(&item.output)
                .display()
                .to_string();
            if let Some(size) = item.file.size {
                known_total = known_total.saturating_add(size);
            } else {
                unknown += 1;
            }
            self.tasks.push(TaskEntry {
                id,
                name,
                output: item.output.clone(),
                status: TaskStatus::Queued,
                written: 0,
                total: item.file.size,
                connections: None,
                error: None,
                started: None,
                meter: Meter::default(),
                retries: 0,
                last_data: Duration::ZERO,
                warned: false,
                pause: Arc::new(AtomicBool::new(false)),
                cancel: Arc::new(AtomicBool::new(false)),
                delete_on_finish: false,
                remove_on_finish: false,
            });
            queued.push((id, item));
        }

        let size = if unknown == 0 {
            format!("共 {}", format_bytes(known_total))
        } else {
            format!("{unknown} 个文件的大小待确认")
        };
        self.logs.push(
            Level::Info,
            format!("下载队列：{} 个文件，{size}", queued.len()),
        );
        self.phase = Phase::Running;
        self.clock.start();
        queued
    }

    pub(super) fn dispatch_action(&self, id: u64) -> Dispatch {
        let Some(task) = self.tasks.iter().find(|task| task.id == id) else {
            return Dispatch::Drop;
        };
        match task.status {
            TaskStatus::Queued => {
                if self.phase == Phase::Running && self.downloading() < self.limits.concurrent_tasks
                {
                    Dispatch::Start
                } else {
                    Dispatch::Wait
                }
            }
            TaskStatus::Paused => Dispatch::Wait,
            _ => Dispatch::Drop,
        }
    }

    pub(super) fn start_task(
        &mut self,
        id: u64,
    ) -> Option<(usize, Arc<AtomicBool>, Arc<AtomicBool>)> {
        let now = self.clock.elapsed();
        let connections = self.limits.connections;
        let task = self.tasks.iter_mut().find(|task| task.id == id)?;
        task.status = TaskStatus::Downloading;
        task.started = Some(now);
        task.meter = Meter {
            sample_at: now,
            ..Default::default()
        };
        task.last_data = now;
        task.warned = false;
        let name = task.name.clone();
        let pause = Arc::clone(&task.pause);
        let cancel = Arc::clone(&task.cancel);
        self.logs.push(
            Level::Info,
            format!("开始下载「{name}」，单文件连接上限 {connections} 路"),
        );
        Some((connections, pause, cancel))
    }

    pub(super) fn update_task(&mut self, id: u64, event: DownloadEvent) {
        let now = self.clock.elapsed();
        let Some(task) = self.tasks.iter_mut().find(|task| task.id == id) else {
            return;
        };
        if let Some((level, message)) = event_message(&event) {
            self.logs.push(level, format!("「{}」{message}", task.name));
        }
        let (written, total, restored) = match event {
            DownloadEvent::Planned {
                connections,
                total,
                resumed,
                ..
            } => {
                task.connections = Some(connections);
                (resumed, total, true)
            }
            DownloadEvent::Retry { .. } | DownloadEvent::Reconnecting { .. } => {
                task.retries += 1;
                return;
            }
            DownloadEvent::Progress { written, total, .. } => (written, total, false),
            DownloadEvent::CheckpointWarning(_)
            | DownloadEvent::CheckpointRestored
            | DownloadEvent::Finished(_) => return,
        };
        task.total = Some(total);
        let delta = written.saturating_sub(task.written);
        if !restored && delta > 0 {
            task.last_data = now;
            task.warned = false;
            task.meter.bytes = task.meter.bytes.saturating_add(delta);
            self.meter.bytes = self.meter.bytes.saturating_add(delta);
        }
        task.written = written;
    }

    pub(super) fn tick(&mut self) {
        if self.phase == Phase::Running {
            self.sample(self.clock.elapsed());
        }
    }

    fn sample(&mut self, now: Duration) {
        self.meter.sample(now);
        let mut stalled = Vec::new();
        for task in &mut self.tasks {
            if task.status != TaskStatus::Downloading {
                task.meter.speed = 0;
                continue;
            }
            task.meter.sample(now);
            let gap = now.saturating_sub(task.last_data).as_secs();
            if gap >= 20 && !task.warned {
                stalled.push((task.name.clone(), gap));
                task.warned = true;
            }
        }
        for (name, gap) in stalled {
            self.logs.push(
                Level::Warn,
                format!("「{name}」已连续 {gap} 秒没有收到新数据，正在等待服务器响应"),
            );
        }
        let elapsed = now.saturating_sub(self.report_at);
        if elapsed >= Duration::from_secs(10) {
            let speed = rate(self.meter.bytes.saturating_sub(self.report_bytes), elapsed);
            self.report_at = now;
            self.report_bytes = self.meter.bytes;
            let progress = self
                .progress()
                .map(|fraction| format!("总进度 {:.1}%", fraction * 100.0))
                .unwrap_or_else(|| {
                    format!("已写入 {}，总大小待确认", format_bytes(self.written()))
                });
            self.logs.push(
                Level::Info,
                format!(
                    "下载中：共 {} 项，{} 个运行中，{} 个排队，已完成 {} 个，失败 {} 个，总速度 {}/s，{progress}",
                    self.batch_size(),
                    self.downloading(),
                    self.queued(),
                    self.completed(),
                    self.failed(),
                    format_bytes(speed),
                ),
            );
        }
    }

    pub(super) fn finish_task(
        &mut self,
        id: u64,
        result: &Result<DownloadResult>,
    ) -> Option<DownloadResult> {
        let pos = self.tasks.iter().position(|task| task.id == id)?;
        let cancelling = self.tasks[pos].status == TaskStatus::Cancelling
            || result.as_ref().is_err_and(|err| err.is::<Cancelled>());

        if cancelling {
            let name = self.tasks[pos].name.clone();
            let output = self.tasks[pos].output.clone();
            let delete_on_finish = self.tasks[pos].delete_on_finish;
            let remove_on_finish = self.tasks[pos].remove_on_finish;
            let shared_path = has_other_live_same_path(&self.tasks, id, &output);
            if delete_on_finish && !shared_path {
                let (freed, deleted_any, error) = remove_local_files(&output);
                if let Some(err) = error {
                    self.logs
                        .push(Level::Warn, format!("清理「{name}」本地残留失败：{err}"));
                } else if deleted_any {
                    self.logs.push(
                        Level::Info,
                        format!(
                            "已清理「{name}」的本地残留（释放 {}）。",
                            format_bytes(freed)
                        ),
                    );
                }
            }
            if remove_on_finish {
                self.tasks.remove(pos);
            } else {
                let task = &mut self.tasks[pos];
                task.status = TaskStatus::Cancelled;
                task.written = 0;
                task.meter.speed = 0;
                task.delete_on_finish = false;
                if !delete_on_finish {
                    self.logs.push(Level::Info, format!("已取消「{name}」"));
                }
            }
            self.sync_phase();
            return None;
        }

        if let Ok(done) = result {
            self.update_task(
                id,
                DownloadEvent::Progress {
                    written: done.total,
                    total: done.total,
                    state: "finished".into(),
                },
            );
        }

        let now = self.clock.elapsed();
        let task = &mut self.tasks[pos];
        let elapsed = now.saturating_sub(task.started.unwrap_or(now));
        task.meter.speed = 0;
        match result {
            Ok(done) => {
                task.status = TaskStatus::Completed;
                let name = task.name.clone();
                let transferred = task.meter.bytes;
                let retries = task.retries;
                let connections = task.connections;
                let speed = rate(transferred, elapsed);
                self.logs.push(
                    Level::Info,
                    format!(
                        "「{name}」下载完成，文件 {}，本次传输 {}，用时 {:.1} 秒，平均 {}/s，共 {} 片，重试 {retries} 次",
                        format_bytes(done.total),
                        format_bytes(transferred),
                        elapsed.as_secs_f64(),
                        format_bytes(speed),
                        done.segments,
                    ),
                );
                if let Some(connections) = connections.filter(|n| *n > 1) {
                    self.logs.push(
                        Level::Debug,
                        format!(
                            "「{name}」按 {connections} 路折算每路平均 {}/s，总速度约 {:.2} Mbps",
                            format_bytes(speed / connections as u64),
                            speed as f64 * 8.0 / 1_000_000.0,
                        ),
                    );
                }
                self.sync_phase();
                Some(done.clone())
            }
            Err(error) => {
                task.status = TaskStatus::Failed;
                task.error = Some(error.to_string());
                let name = task.name.clone();
                let written = task.written;
                let retries = task.retries;
                self.logs.push(
                    Level::Error,
                    format!(
                        "「{name}」下载失败，已写入 {}，重试 {retries} 次。{error}",
                        format_bytes(written),
                    ),
                );
                self.sync_phase();
                None
            }
        }
    }

    pub(super) fn finish(&mut self) {
        self.clock.stop();
        let completed = self.completed();
        let failed = self.failed();
        let cancelled = self.cancelled();
        self.phase = match (completed, failed, cancelled) {
            (0, 0, 0) => {
                if self.empty_plan {
                    Phase::Empty
                } else {
                    Phase::Idle
                }
            }
            (0, 0, _) => Phase::Cancelled,
            (_, 0, 0) => Phase::Completed,
            (0, _, _) => Phase::Failed,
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
                "队列结束：{completed} 个完成，{failed} 个失败，{cancelled} 个取消，本次传输 {}，用时 {:.1} 秒，平均 {}/s",
                format_bytes(self.meter.bytes),
                elapsed.as_secs_f64(),
                format_bytes(self.speed()),
            ),
        );
    }

    fn sync_phase(&mut self) {
        if !matches!(self.phase, Phase::Running | Phase::Paused) {
            return;
        }
        let any_running_or_queued = self.tasks.iter().any(|task| {
            matches!(
                task.status,
                TaskStatus::Downloading | TaskStatus::Queued | TaskStatus::Cancelling
            )
        });
        let any_paused = self
            .tasks
            .iter()
            .any(|task| task.status == TaskStatus::Paused);
        if any_running_or_queued {
            if self.phase != Phase::Running {
                self.phase = Phase::Running;
                self.clock.start();
            }
        } else if any_paused && self.phase != Phase::Paused {
            self.phase = Phase::Paused;
            self.clock.stop();
            self.meter.speed = 0;
        }
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    if cfg!(any(target_os = "macos", target_os = "windows")) {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    } else {
        a == b
    }
}

fn has_other_live_same_path(tasks: &[TaskEntry], self_id: u64, output: &Path) -> bool {
    tasks
        .iter()
        .any(|task| task.id != self_id && task.is_live() && same_path(&task.output, output))
}

fn remove_local_files(output: &Path) -> (u64, bool, Option<String>) {
    let paths = [
        output.to_path_buf(),
        qmeta_path(output),
        qmeta_tmp_path(output),
    ];
    let mut freed = 0u64;
    let mut deleted_any = false;
    let mut first_error = None;
    for path in paths {
        let size = match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => meta.len(),
            Ok(_) => continue,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                if first_error.is_none() {
                    first_error = Some(err.to_string());
                }
                continue;
            }
        };
        match fs::remove_file(&path) {
            Ok(()) => {
                freed = freed.saturating_add(size);
                deleted_any = true;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                if first_error.is_none() {
                    first_error = Some(err.to_string());
                }
            }
        }
    }
    (freed, deleted_any, first_error)
}
