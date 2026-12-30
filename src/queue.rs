//! 文件级队列按显示顺序补位。每个文件独立使用自己的分片连接数和进度通道。

mod progress;
pub use progress::{DownloadState, FileProgress, Phase};

use crate::{
    DownloadEvent, DownloadResult,
    batch::{Plan, PlannedFile},
};
use anyhow::Result;
use futures_util::{StreamExt, stream::FuturesUnordered};
use std::{
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::Duration,
};
use tokio::{
    sync::mpsc,
    time::{MissedTickBehavior, interval},
};

pub const TASK_CHOICES: [usize; 3] = [1, 2, 3];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub connections: usize,
    pub concurrent_tasks: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: 32,
            concurrent_tasks: 3,
        }
    }
}

impl Limits {
    pub fn normalized(self) -> Self {
        Self {
            connections: self.connections.clamp(1, 2048),
            concurrent_tasks: self.concurrent_tasks.clamp(1, 3),
        }
    }
}

pub struct Job {
    pub item: PlannedFile,
    pub connections: usize,
    pub pause: Arc<AtomicBool>,
    pub events: mpsc::UnboundedSender<DownloadEvent>,
}

pub async fn run_queue(
    plan: Plan,
    snapshot: &Mutex<DownloadState>,
    download: impl AsyncFn(Job) -> Result<DownloadResult>,
    mut record: impl FnMut(&DownloadResult),
) {
    snapshot.lock().unwrap().begin(&plan);
    let mut pending = plan.files.into_iter().enumerate();
    let mut running = FuturesUnordered::new();
    let mut tick = interval(Duration::from_millis(200));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        // 暂停时不领取新文件。降低上限不会中断已开始的文件，提高上限会立即补位。
        {
            let mut state = snapshot.lock().unwrap();
            while state.phase == Phase::Running && running.len() < state.limits.concurrent_tasks {
                let Some((index, item)) = pending.next() else {
                    break;
                };
                state.start_file(index, &item);
                let (events, mut receiver) = mpsc::unbounded_channel();
                let transfer = download(Job {
                    item,
                    connections: state.limits.connections,
                    pause: Arc::clone(&state.pause),
                    events,
                });
                running.push(async move {
                    let progress = async {
                        while let Some(event) = receiver.recv().await {
                            snapshot.lock().unwrap().update_file(index, event);
                        }
                    };
                    // 同一文件的事件消费完再结算，迟到的进度不会覆盖其它文件。
                    let (result, ()) = tokio::join!(transfer, progress);
                    (index, result)
                });
            }
        }
        if running.is_empty() && pending.len() == 0 {
            break;
        }
        tokio::select! {
            Some((index, result)) = running.next(), if !running.is_empty() => {
                snapshot.lock().unwrap().finish_file(index, &result);
                if let Ok(completed) = result {
                    record(&completed);
                }
            }
            _ = tick.tick() => snapshot.lock().unwrap().tick(),
        }
    }
    snapshot.lock().unwrap().finish();
}

#[cfg(test)]
mod tests;
