use super::*;
use crate::{
    Cancelled,
    cloud::File,
    downloader::{qmeta_path, qmeta_tmp_path},
};
use anyhow::bail;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};
use tokio::sync::{Barrier, Notify};

fn make_plan_in(dir: &Path, names: &[(&str, Option<u64>)]) -> Plan {
    Plan {
        files: names
            .iter()
            .map(|(name, size)| {
                let mut file = File::direct((*name).to_owned());
                file.size = *size;
                PlannedFile {
                    file,
                    output: dir.join(name),
                }
            })
            .collect(),
        errors: Vec::new(),
    }
}

fn make_plan(names: &[(&str, Option<u64>)]) -> Plan {
    make_plan_in(Path::new("/downloads"), names)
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
    assert_eq!(final_state.completed(), 4);
    assert_eq!(final_state.failed(), 0);
    assert_eq!(final_state.written(), 400);
    assert_eq!(final_state.total(), 400);
    let log_text = final_state.logs.text();
    assert!(log_text.contains("[INFO]"));
    assert!(log_text.contains("分片规划"));
    assert!(log_text.contains("队列结束：4 个完成，0 个失败，0 个取消"));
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
    assert_eq!(final_state.completed(), 1);
    assert_eq!(final_state.failed(), 1);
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

#[tokio::test]
async fn single_task_pause_lets_queued_task_start_and_resume_finishes_both() {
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
    let first_paused = Arc::new(Notify::new());
    let second_done = Arc::new(Notify::new());

    let driver_state = Arc::clone(&state);
    let driver_first_started = Arc::clone(&first_started);
    let driver_first_paused = Arc::clone(&first_paused);
    let driver_second_done = Arc::clone(&second_done);

    let driver = tokio::spawn(async move {
        driver_first_started.notified().await;
        let first_id = driver_state.lock().unwrap().tasks[0].id;
        driver_state.lock().unwrap().pause_tasks(&[first_id]);
        // 等第一个任务确实观察到暂停标志、且第二个排队任务自动补位完成后，再恢复第一个任务。
        driver_first_paused.notified().await;
        driver_second_done.notified().await;
        driver_state.lock().unwrap().resume_tasks(&[first_id]);
    });

    let finished = tokio::time::timeout(
        Duration::from_secs(5),
        run_queue(
            plan,
            &state,
            async |job: Job| {
                if job.item.file.name == "first.bin" {
                    first_started.notify_one();
                    while !job.pause.load(Ordering::Relaxed) {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    first_paused.notify_one();
                    while job.pause.load(Ordering::Relaxed) {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                } else {
                    second_done.notify_one();
                }
                Ok(DownloadResult {
                    output: job.item.output,
                    total: 50,
                    segments: 1,
                })
            },
            |_| {},
        ),
    )
    .await;
    if finished.is_err() {
        let s = state.lock().unwrap();
        let summary: Vec<_> = s
            .tasks
            .iter()
            .map(|t| (t.id, t.name.clone(), t.status))
            .collect();
        panic!(
            "single_task_pause timed out: phase={:?}, tasks={summary:?}, logs={}",
            s.phase,
            s.logs.text()
        );
    }

    driver.await.unwrap();
    let final_state = state.lock().unwrap();
    assert_eq!(final_state.phase, Phase::Completed);
    assert_eq!(final_state.completed(), 2);
}

#[tokio::test]
async fn cancel_running_task_cleans_local_files_and_marks_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let plan = make_plan_in(dir.path(), &[("cancel.mp4", Some(1024))]);
    let target = dir.path().join("cancel.mp4");
    let meta = qmeta_path(&target);
    let tmp = qmeta_tmp_path(&target);

    let state = Arc::new(Mutex::new(DownloadState::default()));
    state
        .lock()
        .unwrap()
        .prepare(dir.path().to_path_buf(), Limits::default(), 1);

    let started = Arc::new(Notify::new());
    let driver_state = Arc::clone(&state);
    let driver_started = Arc::clone(&started);

    let driver = tokio::spawn(async move {
        driver_started.notified().await;
        let id = driver_state.lock().unwrap().tasks[0].id;
        driver_state.lock().unwrap().cancel_tasks(&[id]);
    });

    run_queue(
        plan,
        &state,
        async |job: Job| {
            fs::write(&job.item.output, vec![0u8; 512]).unwrap();
            fs::write(qmeta_path(&job.item.output), b"ledger").unwrap();
            fs::write(qmeta_tmp_path(&job.item.output), b"tmp").unwrap();
            started.notify_one();
            while !job.cancel.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(Cancelled.into())
        },
        |_| panic!("cancelled task must not be recorded as completed"),
    )
    .await;

    driver.await.unwrap();
    assert!(!target.exists());
    assert!(!meta.exists());
    assert!(!tmp.exists());
    let final_state = state.lock().unwrap();
    assert_eq!(final_state.phase, Phase::Cancelled);
    assert_eq!(final_state.tasks[0].status, TaskStatus::Cancelled);
    let logs = final_state.logs.text();
    assert!(logs.contains("已请求取消"));
    assert!(logs.contains("本地残留"));
}

#[tokio::test]
async fn delete_local_removes_files_while_remove_record_keeps_them() {
    let dir = tempfile::tempdir().unwrap();
    let plan = make_plan_in(
        dir.path(),
        &[("keep.mp4", Some(64)), ("drop.mp4", Some(64))],
    );
    let keep_path = dir.path().join("keep.mp4");
    let drop_path = dir.path().join("drop.mp4");

    let state = Mutex::new(DownloadState::default());
    state
        .lock()
        .unwrap()
        .prepare(dir.path().to_path_buf(), Limits::default(), 2);

    run_queue(
        plan,
        &state,
        async |job: Job| {
            fs::write(&job.item.output, vec![1u8; 64]).unwrap();
            Ok(DownloadResult {
                output: job.item.output,
                total: 64,
                segments: 1,
            })
        },
        |_| {},
    )
    .await;

    let (keep_id, drop_id) = {
        let s = state.lock().unwrap();
        (s.tasks[0].id, s.tasks[1].id)
    };
    state.lock().unwrap().remove_task_records(&[keep_id]);
    assert!(keep_path.exists());
    assert_eq!(state.lock().unwrap().tasks.len(), 1);

    state.lock().unwrap().delete_local_tasks(&[drop_id]);
    assert!(!drop_path.exists());
    assert!(state.lock().unwrap().tasks.is_empty());
    assert_eq!(state.lock().unwrap().phase, Phase::Idle);
}
