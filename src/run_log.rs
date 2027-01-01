//! 下载日志统一使用系统本地时间。保留有限的最近记录，避免长时间下载占用过多内存。

use crate::DownloadEvent;
use std::{collections::VecDeque, fmt, sync::Arc};
use time::OffsetDateTime;

const MAX_LINES: usize = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Debug,
    Info,
    Warn,
    Error,
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        })
    }
}

#[derive(Debug, Clone)]
pub struct LogLine {
    pub level: Level,
    pub text: Arc<str>,
}

impl LogLine {
    pub fn new(level: Level, message: &str) -> Self {
        let now = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
        let (h, m, s) = now.to_hms();
        let clean = clean_message(message);
        Self {
            level,
            text: format!("{h:02}:{m:02}:{s:02} [{level}] {clean}").into(),
        }
    }
}

// 不把带签名的直链、身份凭据或可伪造新行的控制符带到面板和剪贴板。
fn clean_message(message: &str) -> String {
    let mut text = message.replace(char::is_control, " ");
    let lower = text.to_ascii_lowercase();
    if let Some(start) = [
        "https://",
        "http://",
        "cookie:",
        "authorization:",
        "token=",
        "password=",
    ]
    .iter()
    .filter_map(|marker| lower.find(marker))
    .min()
    {
        text.truncate(start);
        text.push_str("[敏感内容已隐藏]");
    }
    text
}

#[derive(Debug, Default, Clone)]
pub struct RunLog {
    lines: Arc<VecDeque<LogLine>>,
    seq: u64,
}

impl RunLog {
    pub fn push(&mut self, level: Level, message: impl AsRef<str>) {
        let lines = Arc::make_mut(&mut self.lines);
        if lines.len() >= MAX_LINES {
            lines.pop_front();
        }
        lines.push_back(LogLine::new(level, message.as_ref()));
        self.seq = self.seq.wrapping_add(1);
    }

    pub fn clear(&mut self) {
        Arc::make_mut(&mut self.lines).clear();
        self.seq = self.seq.wrapping_add(1);
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    pub fn seq(&self) -> u64 {
        self.seq
    }

    pub fn lines(&self) -> &VecDeque<LogLine> {
        &self.lines
    }

    pub fn text(&self) -> String {
        self.lines
            .iter()
            .map(|line| line.text.as_ref())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} {}", bytes, UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

pub fn rate(bytes: u64, elapsed: std::time::Duration) -> u64 {
    if elapsed.is_zero() {
        0
    } else {
        (bytes as f64 / elapsed.as_secs_f64()).round() as u64
    }
}

/// 命令行与桌面端共用下载事件的文字，避免把每个数据块都写成一条日志。
pub fn event_message(event: &DownloadEvent) -> Option<(Level, String)> {
    match event {
        DownloadEvent::Planned {
            total,
            connections,
            segments,
            resumed,
            ranged,
        } => {
            let mut message = format!(
                "分片规划：{}，最多 {connections} 路，共 {segments} 片",
                format_bytes(*total)
            );
            if *segments > 0 {
                message.push_str(&format!(
                    "，每片约 {}",
                    format_bytes(total / *segments as u64)
                ));
            }
            if *resumed > 0 {
                message.push_str(&format!("，已从断点恢复 {}", format_bytes(*resumed)));
            }
            if !ranged && *total > 0 {
                message.push_str("。服务器不支持分片下载，按单连接下载。");
                return Some((Level::Warn, message));
            }
            Some((Level::Info, message))
        }
        DownloadEvent::CheckpointWarning(reason) => Some((
            Level::Warn,
            format!(
                "暂时无法保存断点（{reason}），下载继续，稍后自动重试。此时退出可能丢失最近进度。"
            ),
        )),
        DownloadEvent::CheckpointRestored => Some((Level::Info, "已恢复保存断点".into())),
        DownloadEvent::Reconnecting {
            attempt,
            wait,
            reason,
        } => Some((
            Level::Warn,
            format!(
                "{reason}，{} 秒后重新获取下载地址（第 {attempt} 次）",
                wait.as_secs()
            ),
        )),
        DownloadEvent::Retry {
            segment,
            retry,
            max_retries,
            wait,
            reason,
        } => Some((
            Level::Warn,
            format!(
                "分片 {segment} {reason}，{} 毫秒后重试（{retry}/{max_retries}）",
                wait.as_millis()
            ),
        )),
        DownloadEvent::Progress { .. } | DownloadEvent::Finished(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chronological_single_line_log_with_local_time_level_and_no_credentials() {
        let mut log = RunLog::default();
        log.push(Level::Info, "队列已启动");
        log.push(Level::Warn, "重试\n下一片");
        log.push(Level::Error, "下载失败 https://example.org/a?auth=hidden");
        log.push(Level::Debug, "响应 Cookie: private");
        let text = log.text();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 4);
        for line in &lines {
            let clock = line[..8]
                .split(':')
                .map(|part| part.parse::<u8>().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(clock.len(), 3);
            assert!(clock[0] < 24 && clock[1] < 60 && clock[2] < 60);
        }
        assert_eq!(&lines[0][8..], " [INFO] 队列已启动");
        assert_eq!(&lines[1][8..], " [WARN] 重试 下一片");
        assert!(lines[2].contains("[ERROR] 下载失败"));
        assert!(lines[3].contains("[DEBUG] 响应"));
        assert!(!text.contains("hidden") && !text.contains("private"));
    }

    #[test]
    fn only_oldest_logs_are_evicted() {
        let mut log = RunLog::default();
        for n in 0..=MAX_LINES {
            log.push(Level::Info, n.to_string());
        }
        assert_eq!(log.lines().len(), MAX_LINES);
        assert!(log.lines().front().unwrap().text.ends_with("[INFO] 1"));
        assert!(
            log.lines()
                .back()
                .unwrap()
                .text
                .ends_with(&MAX_LINES.to_string())
        );
    }
}
