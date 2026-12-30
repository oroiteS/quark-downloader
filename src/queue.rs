//! 文件级队列按显示顺序补位。每个文件独立控制并发连接数、暂停、取消与进度通道。

mod progress;
pub use progress::{DownloadState, Phase, TaskEntry, TaskStatus};

use crate::{
    DownloadEvent, DownloadResult,
    batch::{Plan, PlannedFile},
};
use anyhow::Result;
use futures_util::{StreamExt, stream::FuturesUnordered};
use progress::Dispatch;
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
    pub cancel: Arc<AtomicBool>,
    pub events: mpsc::UnboundedSender<DownloadEvent>,
}

pub async fn run_queue(
    plan: Plan,
    snapshot: &Mutex<DownloadState>,
    download: impl AsyncFn(Job) -> Result<DownloadResult>,
    mut record: impl FnMut(&DownloadResult),
) {
    let mut pending = snapshot.lock().unwrap().begin(plan);
    let mut running = FuturesUnordered::new();
    let mut tick = interval(Duration::from_millis(200));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        // 单独暂停或整体暂停的排队任务留在原位置；已取消或已移除的直接丢弃；空位立即按顺序补入。
        {
            let mut state = snapshot.lock().unwrap();
            let mut index = 0;
            while index < pending.len() {
                let id = pending[index].0;
                match state.dispatch_action(id) {
                    Dispatch::Drop => {
                        pending.remove(index);
                    }
                    Dispatch::Wait => {
                        index += 1;
                    }
                    Dispatch::Start => {
                        let (id, item) = pending.remove(index);
                        let Some((connections, pause, cancel)) = state.start_task(id) else {
                            continue;
                        };
                        let (events, mut receiver) = mpsc::unbounded_channel();
                        let transfer = download(Job {
                            item,
                            connections,
                            pause,
                            cancel,
                            events,
                        });
                        running.push(async move {
                            let progress = async {
                                while let Some(event) = receiver.recv().await {
                                    snapshot.lock().unwrap().update_task(id, event);
                                }
                            };
                            // 同一文件的事件消费完再结算，迟到的进度不会覆盖其它任务。
                            let (result, ()) = tokio::join!(transfer, progress);
                            (id, result)
                        });
                    }
                }
            }
        }
        if running.is_empty() && pending.is_empty() {
            break;
        }
        tokio::select! {
            Some((id, result)) = running.next(), if !running.is_empty() => {
                let completed = snapshot.lock().unwrap().finish_task(id, &result);
                if let Some(completed) = completed {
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
