use super::*;
use crate::cloud::File;
use anyhow::bail;
use std::{
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};
use tokio::sync::{Barrier, Notify};

fn make_plan(names: &[(&str, Option<u64>)]) -> Plan {
    Plan {
        files: names
            .iter()
            .map(|(name, size)| {
                let mut file = File::direct((*name).to_owned());
                file.size = *size;
                PlannedFile {
                    file,
                    output: PathBuf::from("/downloads").join(name),
                }
            })
            .collect(),
        errors: Vec::new(),
    }
}

#[test]
fn limits_are_clamped_to_valid_ranges() {
    let low = Limits {
        connections: 0,
        concurrent_tasks: 0,
    }
    .normalized();
    assert_eq!(low.connections, 1);
    assert_eq!(low.concurrent_tasks, 1);

    let high = Limits {
        connections: 9999,
        concurrent_tasks: 10,
    }
    .normalized();
    assert_eq!(high.connections, 2048);
    assert_eq!(high.concurrent_tasks, 3);
}

#[tokio::test]
async fn queue_respects_concurrent_task_limit_and_runs_in_parallel() {
    let plan = make_plan(&[
        ("a.bin", Some(100)),
        ("b.bin", Some(100)),
        ("c.bin", Some(100)),
        ("d.bin", Some(100)),
    ]);
    let state = Mutex::new(DownloadState::default());
    state.lock().unwrap().prepare(
        PathBuf::from("/downloads"),
        Limits {
            connections: 16,
            concurrent_tasks: 2,
        },
        4,
    );

    let active = AtomicUsize::new(0);
    let peak = AtomicUsize::new(0);
    let both_running = Barrier::new(2);
    let mut recorded = Vec::new();

    run_queue(
        plan,
        &state,
        async |job: Job| {
            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            assert_eq!(job.connections, 16);
            if matches!(job.item.file.name.as_str(), "a.bin" | "b.bin") {
                both_running.wait().await;
            }
            let _ = job.events.send(DownloadEvent::Planned {
                total: 100,
                connections: job.connections,
                segments: 2,
                resumed: 0,
                ranged: true,
            });
            let _ = job.events.send(DownloadEvent::Progress {
                written: 100,
                total: 100,
                state: "running".into(),
            });
            active.fetch_sub(1, Ordering::SeqCst);
            Ok(DownloadResult {
                output: job.item.output,
                total: 100,
                segments: 2,
            })
        },
        |result| recorded.push(result.output.clone()),
    )
    .await;

    assert_eq!(peak.load(Ordering::SeqCst), 2);
    assert_eq!(recorded.len(), 4);
    let final_state = state.lock().unwrap();
    assert_eq!(final_state.phase, Phase::Completed);
    assert_eq!(final_state.completed, 4);
    assert_eq!(final_state.failed, 0);
    assert_eq!(final_state.written, 400);
    assert_eq!(final_state.total, 400);
    let log_text = final_state.logs.text();
    assert!(log_text.contains("[INFO]"));
    assert!(log_text.contains("分片规划"));
    assert!(log_text.contains("队列结束：4 个完成，0 个失败"));
}

#[tokio::test]
async fn failures_and_retries_log_levels_and_do_not_block_other_files() {
    let plan = make_plan(&[("bad.bin", None), ("good.bin", Some(200))]);
    let state = Mutex::new(DownloadState::default());
    state.lock().unwrap().prepare(
        PathBuf::from("/downloads"),
        Limits {
            connections: 8,
            concurrent_tasks: 1,
        },
        2,
    );

    let mut recorded = Vec::new();
    run_queue(
        plan,
        &state,
        async |job: Job| {
            if job.item.file.name == "bad.bin" {
                let _ = job.events.send(DownloadEvent::Retry {
                    segment: 1,
                    retry: 1,
                    max_retries: 7,
                    wait: Duration::from_millis(150),
                    reason: "连接或读取超时".into(),
                });
                bail!("网络中断");
            }
            let _ = job.events.send(DownloadEvent::Planned {
                total: 200,
                connections: 4,
                segments: 4,
                resumed: 50,
                ranged: true,
            });
            let _ = job.events.send(DownloadEvent::Progress {
                written: 200,
                total: 200,
                state: "running".into(),
            });
            Ok(DownloadResult {
                output: job.item.output,
                total: 200,
                segments: 4,
            })
        },
        |result| recorded.push(result.output.clone()),
    )
    .await;

    assert_eq!(recorded.len(), 1);
    let final_state = state.lock().unwrap();
    assert_eq!(final_state.phase, Phase::Partial);
    assert_eq!(final_state.completed, 1);
    assert_eq!(final_state.failed, 1);
    assert_eq!(final_state.progress(), Some(1.0));
    let log_text = final_state.logs.text();
    assert!(log_text.contains("[WARN]"));
    assert!(log_text.contains("[ERROR]"));
    assert!(log_text.contains("[DEBUG]"));
    assert!(log_text.contains("已从断点恢复"));
    assert!(log_text.contains("本次传输 150 B"));
}

#[tokio::test]
async fn pause_prevents_starting_queued_files_until_resumed() {
    let plan = make_plan(&[("first.bin", Some(50)), ("second.bin", Some(50))]);
    let state = Arc::new(Mutex::new(DownloadState::default()));
    state.lock().unwrap().prepare(
        PathBuf::from("/downloads"),
        Limits {
            connections: 4,
            concurrent_tasks: 1,
        },
        2,
    );

    let first_started = Arc::new(Notify::new());
    let first_finish = Arc::new(Notify::new());
    let second_started = Arc::new(AtomicUsize::new(0));

    let driver_state = Arc::clone(&state);
    let driver_first_started = Arc::clone(&first_started);
    let driver_first_finish = Arc::clone(&first_finish);
    let driver_second_started = Arc::clone(&second_started);

    let driver = tokio::spawn(async move {
        driver_first_started.notified().await;
        driver_state.lock().unwrap().set_paused(true);
        driver_first_finish.notify_one();
        tokio::time::sleep(Duration::from_millis(260)).await;
        assert_eq!(driver_second_started.load(Ordering::SeqCst), 0);
        driver_state.lock().unwrap().set_paused(false);
    });

    run_queue(
        plan,
        &state,
        async |job: Job| {
            if job.item.file.name == "first.bin" {
                first_started.notify_one();
                first_finish.notified().await;
            } else {
                second_started.fetch_add(1, Ordering::SeqCst);
            }
            Ok(DownloadResult {
                output: job.item.output,
                total: 50,
                segments: 1,
            })
        },
        |_| {},
    )
    .await;

    driver.await.unwrap();
    assert_eq!(second_started.load(Ordering::SeqCst), 1);
    let final_state = state.lock().unwrap();
    assert_eq!(final_state.phase, Phase::Completed);
    let log_text = final_state.logs.text();
    assert!(log_text.contains("下载已暂停"));
    assert!(log_text.contains("下载已继续"));
}
