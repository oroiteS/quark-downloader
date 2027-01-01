//! 文件、临时断点和网络连接共用进程的文件描述符。所有下载任务共享同一上限。
use std::sync::OnceLock;
use tokio::sync::Semaphore;

pub(super) struct Connections {
    pub limit: usize,
    pub slots: Semaphore,
}

pub(super) fn shared() -> &'static Connections {
    static POOL: OnceLock<Connections> = OnceLock::new();
    POOL.get_or_init(|| {
        let limit = connection_budget(descriptor_limit());
        Connections {
            limit,
            slots: Semaphore::new(limit),
        }
    })
}

fn connection_budget(limit: u64) -> usize {
    // 为文件、窗口、目录请求和短暂的空闲连接预留空间。连接建立时可能同时尝试 IPv4 和 IPv6。
    (limit.saturating_sub(64) / 2).clamp(1, 2048) as usize
}

#[cfg(unix)]
fn descriptor_limit() -> u64 {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    let old = getrlimit(Resource::Nofile);
    let target = old.maximum.unwrap_or(u64::MAX).min(4096);
    if old.current.is_some_and(|current| current < target) {
        // 只提高当前进程的软上限，不更改系统设置。受限环境下按实际可用值限流。
        let _ = setrlimit(
            Resource::Nofile,
            Rlimit {
                current: Some(target),
                ..old
            },
        );
    }
    getrlimit(Resource::Nofile).current.unwrap_or(u64::MAX)
}

#[cfg(not(unix))]
fn descriptor_limit() -> u64 {
    u64::MAX
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserves_room_for_checkpoints_under_low_limits() {
        assert_eq!(connection_budget(256), 96);
        assert_eq!(connection_budget(32), 1);
        assert!(connection_budget(4096) >= 256 * 3);
        assert_eq!(connection_budget(u64::MAX), 2048);
    }

    #[cfg(unix)]
    #[test]
    fn three_downloaders_share_slots_and_can_still_save_under_256_fds() {
        use crate::{
            Downloader,
            planner::Segment,
            qmeta::{self, QMeta},
        };
        use rustix::process::{Resource, Rlimit, setrlimit};
        // 只在独立子进程中压低硬上限，不能影响并行执行的其他测试。
        const CHILD: &str = "FEIWU_LOW_FD_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg("downloader::connections::tests::three_downloaders_share_slots_and_can_still_save_under_256_fds")
                .arg("--nocapture")
                .env(CHILD,"1")
                .status().unwrap();
            assert!(result.success());
            return;
        }
        setrlimit(
            Resource::Nofile,
            Rlimit {
                current: Some(256),
                maximum: Some(256),
            },
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let clients: Vec<_> = (0..3).map(|_| Downloader::new().unwrap()).collect();
        let mut active = Vec::new();
        for _ in 0..128 {
            for client in &clients {
                if let Ok(slot) = client.connections.slots.try_acquire() {
                    active.push((slot, std::os::unix::net::UnixStream::pair().unwrap()));
                }
            }
        }
        assert_eq!(active.len(), 96);
        let meta = QMeta {
            total: 8,
            written: vec![4],
        };
        let segments = [Segment {
            index: 0,
            start: 0,
            end: 7,
        }];
        let path = dir.path().join("video.qmeta");
        qmeta::save(&path, &meta, &segments).unwrap();
        assert_eq!(qmeta::load(&path, &segments).unwrap(), meta);
        drop(active);
        assert_eq!(shared().slots.available_permits(), 96);
    }
}
